//! HTTP API: OpenAI- and Anthropic-compatible client endpoints and the model
//! file server.

use std::{
    convert::Infallible,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{delete, get, patch, post},
};
use bicycle_protocol::{
    openai::{
        AssistantMessage, ChatChoice, ChatCompletionChunk, ChatCompletionRequest,
        ChatCompletionResponse, ChunkChoice, Delta, ErrorResponse, FinishReason as OpenAiFinish,
        Model, ModelList, Role, SSE_DONE, Stop,
    },
    v1::{ChatMessage, ErrorCode, GenerateRequest, SamplingParams},
};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt},
    sync::{Mutex as AsyncMutex, OwnedMutexGuard, mpsc},
};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::io::ReaderStream;
use tower_http::{cors::CorsLayer, trace::TraceLayer};

use crate::{
    agent, anthropic_api,
    api_keys::{ApiKeyStore, ApiPrincipal, SCOPE_CONVERSATIONS, SCOPE_FILES, SCOPE_INFERENCE},
    api_keys_api,
    audit::AuditLog,
    chat::{self, ChatError, PumpEvent, TurnRecorder},
    completions_api,
    config::{ApiConfig, RouterConfig},
    control_api, conversations_api,
    downloader::DownloadManager,
    embeddings_api, grammar,
    kb::KbStore,
    kb_api,
    mcp::{self, McpManager},
    pairing::{PairingManager, constant_time_eq},
    registry::DeviceRegistry,
    repo::ModelRepository,
    responses_api, routing,
    scheduler::{RouteError, Scheduler},
    session::{MessageStatus, SessionRuntimes, SessionStore, StoredMessage},
    session_api,
    tools::{self, Envelope, ToolChoice, ToolSpec},
    worker_link::{ConnectionManager, Generation, LinkError},
    workspace_api,
};

/// Read buffer for streamed model files: large enough to keep a phone's
/// download saturated without holding a whole model in memory.
const FILE_STREAM_CHUNK: usize = 256 * 1024;

/// Shared router state.
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<RouterConfig>,
    pub repo: Arc<ModelRepository>,
    pub registry: Arc<Mutex<DeviceRegistry>>,
    /// Live worker connections.
    pub workers: ConnectionManager,
    /// Placement pool shared with the worker link.
    pub scheduler: Arc<AsyncMutex<Scheduler>>,
    /// Router identity and pairing token (also guards `/control/*`).
    pub pairing: Arc<PairingManager>,
    /// Client keys for `/v1/*` (the legacy config key is also accepted).
    pub api_keys: Arc<ApiKeyStore>,
    /// Durable chat history.
    pub sessions: Arc<SessionStore>,
    /// Document collections, chunks and embeddings for the RAG assistant.
    pub kb: Arc<KbStore>,
    /// External MCP tool servers.
    pub mcp: Arc<McpManager>,
    /// Durable audit trail of router-side tool executions.
    pub audit: Arc<AuditLog>,
    /// One single-flight lock per session (a phone has a single KV slot).
    pub runtimes: SessionRuntimes,
    /// Model transfer queue and progress feed.
    pub downloads: DownloadManager,
}

pub fn build_router(state: AppState) -> Router {
    let cors = cors_layer(&state.config.api);
    let body_limit = state.config.api.max_body_mb.saturating_mul(1024 * 1024);

    Router::new()
        .merge(v1_routes(&state))
        .merge(ui_routes())
        .merge(public_routes())
        .layer(TraceLayer::new_for_http())
        .layer(DefaultBodyLimit::max(body_limit))
        .layer(cors)
        .with_state(state)
}

/// Client inference surface (`/v1/*`): OpenAI-compatible chat completions,
/// Responses, legacy completions and Conversations, Anthropic-compatible
/// Messages. Behind an API key when one is set.
fn v1_routes(state: &AppState) -> Router<AppState> {
    Router::new()
        // Models.
        .route("/v1/models", get(list_models))
        .route("/v1/models/{model_id}", get(get_model))
        // Inference.
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/messages", post(anthropic_api::messages))
        .route("/v1/responses", post(responses_api::responses))
        .route("/v1/completions", post(completions_api::completions))
        .route("/v1/embeddings", post(embeddings_api::embeddings))
        // Knowledge base assistant: retrieval + cited answer.
        .route("/v1/kb/query", post(kb_api::query))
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
            get(conversations_api::list_conversations).post(conversations_api::create_conversation),
        )
        .route(
            "/v1/conversations/{id}",
            get(conversations_api::get_conversation)
                .post(conversations_api::update_conversation)
                .patch(conversations_api::update_conversation)
                .delete(conversations_api::delete_conversation),
        )
        .route(
            "/v1/conversations/{id}/items",
            get(conversations_api::list_items).post(conversations_api::create_items),
        )
        .route(
            "/v1/conversations/{id}/items/{item_id}",
            get(conversations_api::get_item).delete(conversations_api::delete_item),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_api_key,
        ))
}

/// Desktop UI (`/control/*`): handlers check the pairing token themselves.
fn ui_routes() -> Router<AppState> {
    Router::new()
        .route("/control/overview", get(control_api::overview))
        .route(
            "/control/devices/{device_id}",
            patch(control_api::rename_device).delete(control_api::remove_device),
        )
        .route(
            "/control/workers/{device_id}/load",
            post(control_api::load_worker),
        )
        .route(
            "/control/workers/{device_id}/unload",
            post(control_api::unload_worker),
        )
        .route(
            "/control/workers/{device_id}/switch",
            post(control_api::switch_worker),
        )
        .route(
            "/control/workers/{device_id}/sync",
            post(control_api::sync_worker),
        )
        .route(
            "/control/workers/{device_id}/delete-model",
            post(control_api::delete_worker_model),
        )
        .route("/control/pairing", get(control_api::pairing))
        .route("/control/pairing/rotate", post(control_api::rotate_pairing))
        .route(
            "/control/pairing/requests",
            get(control_api::pairing_requests),
        )
        .route(
            "/control/pairing/requests/{id}",
            post(control_api::decide_pairing_request),
        )
        .route(
            "/control/downloads",
            get(control_api::list_downloads).delete(control_api::clear_downloads),
        )
        .route(
            "/control/downloads/events",
            get(control_api::download_events),
        )
        .route(
            "/control/downloads/{model_id}",
            post(control_api::start_download),
        )
        .route(
            "/control/downloads/{model_id}/cancel",
            post(control_api::cancel_download),
        )
        .route(
            "/control/models/{model_id}",
            delete(control_api::delete_model),
        )
        .route(
            "/control/models/{model_id}/sources/probe",
            post(control_api::probe_model_sources),
        )
        .route("/control/logs", get(control_api::logs))
        // Chat sessions: the desktop view of the Conversations API.
        .route(
            "/control/sessions",
            get(session_api::list_sessions).post(session_api::create_session),
        )
        .route(
            "/control/sessions/{id}",
            get(session_api::session_detail)
                .patch(session_api::update_session)
                .delete(session_api::delete_session),
        )
        .route(
            "/control/sessions/{id}/messages",
            post(session_api::send_message),
        )
        // Client API keys for /v1.
        .route(
            "/control/api-keys",
            get(api_keys_api::list_keys).post(api_keys_api::create_key),
        )
        .route(
            "/control/api-keys/{id}",
            get(api_keys_api::get_key)
                .patch(api_keys_api::update_key)
                .delete(api_keys_api::delete_key),
        )
        .route(
            "/control/api-keys/{id}/rotate",
            post(api_keys_api::rotate_key),
        )
        // Knowledge base management.
        .route(
            "/control/kb/collections",
            get(kb_api::list_collections).post(kb_api::create_collection),
        )
        .route(
            "/control/kb/collections/{id}",
            delete(kb_api::delete_collection),
        )
        .route(
            "/control/kb/collections/{id}/documents",
            get(kb_api::list_documents).post(kb_api::add_document),
        )
        .route("/control/kb/collections/{id}/search", post(kb_api::search))
        .route("/control/kb/query", post(kb_api::console_query))
        .route(
            "/control/kb/documents/{id}/chunks",
            get(kb_api::list_chunks),
        )
        .route(
            "/control/kb/documents/{id}",
            delete(kb_api::delete_document),
        )
        // Workspace files shared with router-side tools.
        .route("/control/workspace", get(workspace_api::list))
        .route("/control/workspace/file", get(workspace_api::file))
        .route(
            "/control/workspace/dirs",
            get(workspace_api::dirs).post(workspace_api::create_dir),
        )
        // Durable tool-execution audit trail.
        .route("/control/audit", get(crate::audit::list_audit))
        // MCP servers connected at startup.
        .route("/control/mcp", get(mcp::status))
}

/// Phone-facing endpoints: file downloads use the device/registry token.
fn public_routes() -> Router<AppState> {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/models", get(list_repo_models))
        .route("/model-logos/{id}", get(serve_model_logo))
        .route("/models/{id}/{file}", get(serve_model_file))
}

/// CORS: configured origins, or permissive when the list is empty (dev).
fn cors_layer(api: &ApiConfig) -> CorsLayer {
    if api.allowed_origins.is_empty() {
        return CorsLayer::permissive();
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
            axum::http::HeaderName::from_static("api-key"),
            axum::http::HeaderName::from_static("x-api-key"),
            axum::http::HeaderName::from_static("anthropic-version"),
            axum::http::HeaderName::from_static("anthropic-beta"),
        ])
}

/// Require a valid key on `/v1/*`.
///
/// Accepted secrets, in order: the legacy single key from the config
/// (`[api] key`, then `auth_token`) and any active stored key. With neither
/// configured the API stays open (development mode).
async fn require_api_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request,
    next: Next,
) -> Result<Response, Response> {
    let legacy = state
        .config
        .api
        .key
        .as_deref()
        .or(state.config.auth_token.as_deref());
    let provided = provided_token(&headers);

    let mut principal = None;
    if let Some(token) = provided {
        if let Some(expected) = legacy
            && constant_time_eq(token, expected)
        {
            principal = Some(ApiPrincipal::legacy());
        }
        if principal.is_none() {
            principal = state.api_keys.verify(token);
        }
    }
    let open = legacy.is_none() && state.api_keys.allows_anonymous();
    let Some(principal) = principal.or_else(|| open.then(ApiPrincipal::legacy)) else {
        return Err(openai_error(
            StatusCode::UNAUTHORIZED,
            "invalid_request_error",
            "Invalid API key.",
            None,
            Some("invalid_api_key"),
        ));
    };

    // Coarse scopes: history management and inference are separable.
    let required = if request.uri().path().starts_with("/v1/conversations") {
        SCOPE_CONVERSATIONS
    } else {
        SCOPE_INFERENCE
    };
    if !principal.allows(required) {
        return Err(openai_error(
            StatusCode::FORBIDDEN,
            "permission_error",
            format!("This API key cannot use the {required:?} scope."),
            None,
            Some("insufficient_permissions"),
        ));
    }
    Ok(next.run(request).await)
}

/// Bearer token from `Authorization`, the Azure-style `api-key` header, or the
/// Anthropic `x-api-key` header.
fn provided_token(headers: &HeaderMap) -> Option<&str> {
    if let Some(authorization) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        && let Some((scheme, token)) = authorization.split_once(' ')
        && scheme.eq_ignore_ascii_case("bearer")
    {
        return Some(token);
    }
    headers
        .get("api-key")
        .or_else(|| headers.get("x-api-key"))
        .and_then(|value| value.to_str().ok())
}

async fn healthz() -> &'static str {
    "ok"
}

/// 501 for OpenAI endpoints this stack cannot serve (images, audio,
/// moderations): the generation workers only run text-in/text-out GGUF models.
async fn unsupported_endpoint() -> Response {
    openai_error(
        StatusCode::NOT_IMPLEMENTED,
        "invalid_request_error",
        "This endpoint is not supported: Bicycle workers serve text generation and embeddings only (images, audio and moderations need model types the router cannot run).",
        None,
        Some("not_supported"),
    )
}

/// Optional filters for `GET /v1/models`.
#[derive(Debug, Default, serde::Deserialize)]
struct ModelListQuery {
    /// Return the whole repository instead of only usable models.
    all: Option<bool>,
    /// Keep only models whose weights are present in the PC repository.
    downloaded: Option<bool>,
}

/// OpenAI-style model list backed by the repository.
///
/// By default only models that can actually answer a request are listed:
/// those installed on a connected worker (an inactive model is loaded on
/// demand). `?all=true` restores the full repository list and
/// `?downloaded=true` narrows any list to models whose file is on the PC.
async fn list_models(
    State(state): State<AppState>,
    Query(query): Query<ModelListQuery>,
) -> Json<ModelList> {
    let available = if query.all == Some(true) {
        None
    } else {
        let mut ids = std::collections::HashSet::new();
        for status in state.workers.list().await {
            ids.extend(status.installed_models);
            if !status.active_model.is_empty() {
                ids.insert(status.active_model);
            }
        }
        Some(ids)
    };

    let models = state
        .repo
        .list()
        .into_iter()
        .filter(|m| query.downloaded != Some(true) || state.repo.is_downloaded(m))
        .filter(|m| available.as_ref().is_none_or(|ids| ids.contains(&m.id)))
        .map(|m| Model::new(m.id, "bicycle", 0))
        .collect();
    Json(ModelList::new(models))
}

/// `GET /v1/models/{model_id}`: one model, OpenAI shape.
async fn get_model(State(state): State<AppState>, Path(model_id): Path<String>) -> Response {
    match state.repo.get(&model_id) {
        Some(model) => Json(Model::new(model.id, "bicycle", 0)).into_response(),
        None => openai_error(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            format!("The model `{model_id}` does not exist."),
            Some("model"),
            Some("model_not_found"),
        ),
    }
}

/// OpenAI-compatible chat completions backed by a connected worker.
async fn chat_completions(
    State(state): State<AppState>,
    OpenAiJson(mut req): OpenAiJson<ChatCompletionRequest>,
) -> Response {
    // `"model": "auto"` is resolved before validation: a policy may point the
    // request at any installed model.
    let mut preferred_device = None;
    if req.model == routing::AUTO_MODEL {
        let text = req
            .messages
            .iter()
            .rev()
            .find(|message| message.role == Role::User)
            .map(|message| message.text())
            .unwrap_or_default();
        match routing::resolve(&state, &text, &req.model).await {
            Ok(Some(decision)) => {
                tracing::info!(
                    target: "bicycle::routing",
                    intent = %decision.intent,
                    model = %decision.model,
                    classifier = decision.classifier,
                    classifier_ms = decision.classifier_ms,
                    "routed request"
                );
                req.model = decision.model;
                preferred_device = decision.device;
            }
            Ok(None) => {}
            Err(err) => {
                return openai_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    err,
                    Some("model"),
                    Some("routing_failed"),
                );
            }
        }
    }
    if state.repo.get(&req.model).is_none() {
        return openai_error(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            format!("The model `{}` does not exist.", req.model),
            Some("model"),
            Some("model_not_found"),
        );
    }

    if req.messages.is_empty() {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "`messages` must contain at least one message.",
            Some("messages"),
            Some("missing_required_parameter"),
        );
    }
    if req.n.unwrap_or(1) > 1 {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "`n` greater than 1 is not supported.",
            Some("n"),
            Some("unsupported_parameter"),
        );
    }
    let mut tool_specs = match tools::parse_tools(req.tools.as_ref()) {
        Ok(specs) => specs,
        Err(message) => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                message,
                Some("tools"),
                Some("invalid_parameter"),
            );
        }
    };
    // Router-side execution also offers the tools of connected MCP servers.
    if req.auto_execute_tools.unwrap_or(false) {
        tool_specs.extend(state.mcp.tool_specs());
    }
    let tool_choice = match tools::parse_tool_choice(req.tool_choice.as_ref(), &tool_specs) {
        Ok(choice) => choice,
        Err(message) => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                message,
                Some("tool_choice"),
                Some("invalid_parameter"),
            );
        }
    };
    let tools_enabled = !tool_specs.is_empty() && tool_choice != ToolChoice::None;
    if tool_specs.is_empty()
        && matches!(tool_choice, ToolChoice::Required | ToolChoice::Function(_))
    {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "`tool_choice` requires at least one tool.",
            Some("tool_choice"),
            Some("invalid_parameter"),
        );
    }
    let response_grammar = match response_format_grammar(req.response_format.as_ref()) {
        Ok(grammar) => grammar,
        Err(message) => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                message,
                Some("response_format"),
                Some("invalid_parameter"),
            );
        }
    };
    if tools_enabled && response_grammar.is_some() {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "`response_format` cannot be combined with `tools`.",
            Some("response_format"),
            Some("invalid_parameter"),
        );
    }
    let grammar = if tools_enabled {
        Some(grammar::tool_envelope_grammar(&tool_specs, &tool_choice))
    } else {
        response_grammar
    };

    // The explicit session id wins, then the Conversations id; `user` remains
    // a fallback affinity key.
    let explicit_session = req.session_id.is_some() || req.conversation_id.is_some();
    let session_id = req
        .session_id
        .clone()
        .or_else(|| req.conversation_id.clone())
        .or_else(|| req.user.clone())
        .unwrap_or_else(|| "default".to_owned());

    // A Conversations id must exist (OpenAI semantics). The Bicycle
    // `session_id` extension keeps auto-creating sessions from the turn.
    if req.session_id.is_none() && req.conversation_id.is_some() {
        match state.sessions.get(&session_id).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                return openai_error(
                    StatusCode::NOT_FOUND,
                    "invalid_request_error",
                    format!("Conversation {session_id:?} not found."),
                    Some("conversation_id"),
                    Some("conversation_not_found"),
                );
            }
            Err(err) => {
                return openai_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "server_error",
                    err.to_string(),
                    None,
                    Some("internal_error"),
                );
            }
        }
    }

    // A phone has one KV slot: never run two generations of one conversation
    // at the same time.
    let Some(session_guard) = state.runtimes.try_lock(&session_id).await else {
        return openai_error(
            StatusCode::CONFLICT,
            "invalid_request_error",
            "Another request is already running for this session.",
            None,
            Some("session_busy"),
        );
    };

    let streaming = req.is_streaming();
    let include_usage = req.include_usage();
    let stop = req.stop.clone();
    let model = req.model.clone();
    let ttft = Duration::from_secs(state.config.api.ttft_timeout_secs);
    let token_timeout = Duration::from_secs(state.config.api.token_timeout_secs);

    // Replay stored history when the client sends only the new user message.
    let mut worker_request = to_worker_request(&req, &session_id, &state.config.api, grammar);
    if (explicit_session || req.user.is_some()) && req.messages.len() == 1 {
        match state
            .sessions
            .history(&session_id, chat::MAX_HISTORY_MESSAGES)
            .await
        {
            Ok(recent) => {
                let messages = std::mem::take(&mut worker_request.messages);
                worker_request.messages = merge_history(recent, messages);
            }
            Err(err) => tracing::warn!(%err, "cannot load session history"),
        }
    }
    if tools_enabled {
        prepend_protocol(&mut worker_request.messages, &tool_specs);
    }

    let mut recorder = TurnRecorder::new(
        state.sessions.clone(),
        session_id.clone(),
        model.clone(),
        String::new(),
        req.messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .map(|m| m.text()),
    );

    // Bicycle extension: run the tools here and keep generating until the
    // model answers. Streaming stays in the client-executed mode above.
    if tools_enabled && req.auto_execute_tools.unwrap_or(false) {
        if streaming {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "`auto_execute_tools` does not support streaming yet.",
                Some("auto_execute_tools"),
                Some("unsupported_parameter"),
            );
        }
        let outcome = match agent::run_agent_loop(
            &state,
            &session_id,
            &mut worker_request,
            &tool_specs,
            state.config.agent.max_tool_rounds,
            preferred_device.as_deref(),
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(err) => {
                recorder
                    .finish(
                        "",
                        MessageStatus::Error,
                        "error",
                        None,
                        Some(&err.to_string()),
                    )
                    .await;
                return chat_error_response(err);
            }
        };
        recorder
            .finish(
                &outcome.text,
                MessageStatus::Complete,
                finish_name(outcome.finish),
                outcome.usage,
                None,
            )
            .await;
        let mut response = ChatCompletionResponse::new(
            format!("chatcmpl-{}", bicycle_protocol::session::new_request_id()),
            model,
            now_secs(),
        );
        response.choices.push(ChatChoice {
            index: 0,
            message: AssistantMessage {
                role: Role::Assistant,
                content: outcome.tool_calls.is_none().then_some(outcome.text),
                tool_calls: outcome.tool_calls,
                refusal: None,
            },
            finish_reason: Some(outcome.finish),
        });
        response.usage = outcome.usage;
        return Json(response).into_response();
    }

    let dispatched = match chat::dispatch_chat_with(
        &state,
        &session_id,
        &worker_request,
        preferred_device.as_deref(),
    )
    .await
    {
        Ok(dispatched) => dispatched,
        Err(err) => {
            recorder
                .finish(
                    "",
                    MessageStatus::Error,
                    "error",
                    None,
                    Some(&err.to_string()),
                )
                .await;
            return chat_error_response(err);
        }
    };
    recorder.set_device(&dispatched.device_id);
    let generation = dispatched.generation;

    let id = format!("chatcmpl-{}", generation.request_id);
    let created = now_secs();
    if streaming {
        if tools_enabled {
            stream_tool_response(
                generation,
                id,
                model,
                stop,
                include_usage,
                recorder,
                ttft,
                token_timeout,
                session_guard,
            )
        } else {
            stream_response(
                generation,
                id,
                model,
                stop,
                include_usage,
                recorder,
                ttft,
                token_timeout,
                session_guard,
            )
        }
    } else {
        match collect_completion(generation, stop, ttft, token_timeout, &mut recorder).await {
            Ok(mut completion) => {
                let mut tool_calls = None;
                if tools_enabled {
                    match tools::parse_envelope(&completion.text) {
                        Some(Envelope::Final(content)) => completion.text = content,
                        Some(Envelope::ToolCall { name, arguments }) => {
                            tool_calls = Some(vec![tools::tool_call(&name, &arguments)]);
                            completion.finish = OpenAiFinish::ToolCalls;
                        }
                        // Grammar-constrained output should always parse;
                        // an unconstrained worker reply is passed through.
                        None => {}
                    }
                }
                let mut response = ChatCompletionResponse::new(id, model, created);
                response.choices.push(ChatChoice {
                    index: 0,
                    message: AssistantMessage {
                        role: Role::Assistant,
                        content: (tool_calls.is_none()).then_some(completion.text),
                        tool_calls,
                        refusal: None,
                    },
                    finish_reason: Some(completion.finish),
                });
                response.usage = completion.usage;
                Json(response).into_response()
            }
            Err(response) => response,
        }
    }
}

/// Prepend stored history to the messages sent by the client.
fn merge_history(history: Vec<StoredMessage>, messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
    let mut merged: Vec<ChatMessage> = history
        .into_iter()
        .map(|m| ChatMessage {
            role: m.role,
            content: m.content,
        })
        .collect();
    merged.extend(messages);
    merged
}

/// Map an OpenAI request onto the worker's generate request.
///
/// Tool history is flattened to plain text: the worker protocol only carries
/// `role` + `content`, and the envelope protocol is text anyway.
fn to_worker_request(
    req: &ChatCompletionRequest,
    session_id: &str,
    api: &ApiConfig,
    grammar: Option<String>,
) -> GenerateRequest {
    GenerateRequest {
        session_id: session_id.to_owned(),
        model_id: req.model.clone(),
        messages: req
            .messages
            .iter()
            .map(|m| ChatMessage {
                role: match m.role {
                    Role::Tool => "user".to_owned(),
                    role => role.as_str().to_owned(),
                },
                content: worker_message_text(m),
            })
            .collect(),
        sampling: Some(SamplingParams {
            temperature: req.temperature.unwrap_or(api.sampling.temperature),
            top_p: req.top_p.unwrap_or(api.sampling.top_p),
            top_k: req.top_k.unwrap_or(api.sampling.top_k),
            repeat_penalty: req.repeat_penalty.unwrap_or(api.sampling.repeat_penalty),
            seed: req.seed.map_or(0, |seed| seed as u64),
            max_tokens: req.max_output_tokens().unwrap_or(api.default_max_tokens),
        }),
        grammar_gbnf: grammar.unwrap_or_default(),
        chat_template_override: String::new(),
    }
}

/// Text of one request message, keeping tool results and prior calls visible
/// to the model in a plain-chat form.
fn worker_message_text(message: &bicycle_protocol::openai::ChatMessage) -> String {
    let mut text = message.text();
    if message.role == Role::Tool {
        return format!("【工具结果】\n{text}");
    }
    if let Some(calls) = &message.tool_calls {
        for call in calls {
            text.push_str(&format!(
                "\n{{\"action\":\"tool\",\"name\":\"{}\",\"arguments\":{}}}",
                call.function.name, call.function.arguments
            ));
        }
    }
    text
}

/// Put the tool protocol at the very front of the prompt, merging into an
/// existing leading system message when there is one.
pub(crate) fn prepend_protocol(messages: &mut Vec<ChatMessage>, specs: &[ToolSpec]) {
    let protocol = tools::protocol_prompt(specs);
    match messages.first_mut() {
        Some(first) if first.role == "system" => {
            first.content = format!("{protocol}\n\n{}", first.content);
        }
        _ => messages.insert(
            0,
            ChatMessage {
                role: "system".to_owned(),
                content: protocol,
            },
        ),
    }
}

/// Worker grammar implied by the OpenAI `response_format` field.
fn response_format_grammar(format: Option<&serde_json::Value>) -> Result<Option<String>, String> {
    let Some(format) = format else {
        return Ok(None);
    };
    match format.get("type").and_then(serde_json::Value::as_str) {
        None | Some("text") => Ok(None),
        Some("json_object") => Ok(Some(grammar::json_value_grammar())),
        Some("json_schema") => {
            let schema = format
                .get("json_schema")
                .and_then(|wrapper| wrapper.get("schema"))
                .or_else(|| format.get("json_schema"))
                .ok_or("`json_schema` is required")?;
            grammar::json_schema_grammar(schema)
                .map(Some)
                .map_err(|err| format!("invalid JSON schema: {err}"))
        }
        Some(other) => Err(format!("unsupported `response_format.type` {other:?}")),
    }
}

/// Aggregate the worker stream into one non-streaming response.
async fn collect_completion(
    mut generation: Generation,
    stop: Option<Stop>,
    ttft: Duration,
    token_timeout: Duration,
    recorder: &mut TurnRecorder,
) -> Result<chat::Aggregated, Response> {
    match chat::aggregate(&mut generation, stop.as_ref(), ttft, token_timeout).await {
        Ok(completion) => {
            recorder
                .finish(
                    &completion.text,
                    MessageStatus::Complete,
                    finish_name(completion.finish),
                    completion.usage,
                    None,
                )
                .await;
            Ok(completion)
        }
        Err(chat::AggregateError::Worker {
            code,
            message,
            text,
        }) => {
            recorder
                .finish(&text, MessageStatus::Error, "error", None, Some(&message))
                .await;
            Err(worker_error(code, message))
        }
        Err(chat::AggregateError::Timeout { text }) => {
            recorder
                .finish(
                    &text,
                    MessageStatus::Error,
                    "timeout",
                    None,
                    Some("worker_timeout"),
                )
                .await;
            Err(openai_error(
                StatusCode::GATEWAY_TIMEOUT,
                "timeout",
                "The worker did not answer in time.",
                None,
                Some("worker_timeout"),
            ))
        }
        Err(chat::AggregateError::Disconnected { text }) => {
            recorder
                .finish(
                    &text,
                    MessageStatus::Error,
                    "error",
                    None,
                    Some("worker_disconnected"),
                )
                .await;
            Err(openai_error(
                StatusCode::BAD_GATEWAY,
                "server_error",
                "The worker connection closed before the request finished.",
                None,
                Some("worker_disconnected"),
            ))
        }
    }
}

/// Buffered SSE for tool-enabled turns.
///
/// The envelope must be parsed before anything reaches the client (it becomes
/// either text or `tool_calls`), so tokens are aggregated first and replayed
/// as one content or tool-call delta. Token-level streaming resumes for turns
/// without tools.
#[allow(clippy::too_many_arguments)]
fn stream_tool_response(
    generation: Generation,
    id: String,
    model: String,
    stop: Option<Stop>,
    include_usage: bool,
    mut recorder: TurnRecorder,
    ttft: Duration,
    token_timeout: Duration,
    session_guard: OwnedMutexGuard<()>,
) -> Response {
    let created = now_secs();
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);

    tokio::spawn(async move {
        let _session_guard = session_guard;
        let mut generation = generation;
        match chat::aggregate(&mut generation, stop.as_ref(), ttft, token_timeout).await {
            Ok(completion) => {
                let mut text = completion.text;
                let mut tool_calls = None;
                let mut finish = completion.finish;
                match tools::parse_envelope(&text) {
                    Some(Envelope::Final(content)) => text = content,
                    Some(Envelope::ToolCall { name, arguments }) => {
                        tool_calls = Some(vec![tools::tool_call(&name, &arguments)]);
                        finish = OpenAiFinish::ToolCalls;
                        text.clear();
                    }
                    None => {}
                }
                recorder
                    .finish(
                        &text,
                        MessageStatus::Complete,
                        finish_name(finish),
                        completion.usage,
                        None,
                    )
                    .await;
                let _ = tx
                    .send(Ok(sse_json(&role_chunk(
                        &id,
                        &model,
                        created,
                        include_usage,
                    ))))
                    .await;
                if let Some(calls) = tool_calls {
                    let mut chunk = ChatCompletionChunk::new(&id, &model, created)
                        .with_include_usage(include_usage);
                    chunk.choices.push(ChunkChoice {
                        index: 0,
                        delta: Delta {
                            tool_calls: Some(calls),
                            ..Delta::default()
                        },
                        finish_reason: None,
                    });
                    let _ = tx.send(Ok(sse_json(&chunk))).await;
                } else if !text.is_empty() {
                    let _ = tx
                        .send(Ok(sse_json(
                            &ChatCompletionChunk::content(&id, &model, created, text)
                                .with_include_usage(include_usage),
                        )))
                        .await;
                }
                let _ = tx
                    .send(Ok(sse_json(
                        &ChatCompletionChunk::finish(&id, &model, created, finish)
                            .with_include_usage(include_usage),
                    )))
                    .await;
                if include_usage && let Some(usage) = completion.usage {
                    let _ = tx
                        .send(Ok(sse_json(&ChatCompletionChunk::usage(
                            &id, &model, created, usage,
                        ))))
                        .await;
                }
            }
            Err(chat::AggregateError::Worker {
                code,
                message,
                text,
            }) => {
                recorder
                    .finish(&text, MessageStatus::Error, "error", None, Some(&message))
                    .await;
                let _ = tx
                    .send(Ok(sse_json(&worker_error_body(code, message))))
                    .await;
            }
            Err(chat::AggregateError::Timeout { text }) => {
                recorder
                    .finish(
                        &text,
                        MessageStatus::Error,
                        "timeout",
                        None,
                        Some("worker_timeout"),
                    )
                    .await;
                let err = ErrorResponse::new(
                    "timeout",
                    "The worker did not answer in time.",
                    None,
                    Some("worker_timeout"),
                );
                let _ = tx.send(Ok(sse_json(&err))).await;
            }
            Err(chat::AggregateError::Disconnected { text }) => {
                recorder
                    .finish(
                        &text,
                        MessageStatus::Error,
                        "error",
                        None,
                        Some("worker_disconnected"),
                    )
                    .await;
                let err = ErrorResponse::new(
                    "server_error",
                    "The worker connection closed before the request finished.",
                    None,
                    Some("worker_disconnected"),
                );
                let _ = tx.send(Ok(sse_json(&err))).await;
            }
        }
        let _ = tx.send(Ok(Event::default().data(SSE_DONE))).await;
    });

    Sse::new(ReceiverStream::new(rx))
        .keep_alive(KeepAlive::default())
        .into_response()
}

fn finish_name(finish: OpenAiFinish) -> &'static str {
    match finish {
        OpenAiFinish::Stop => "stop",
        OpenAiFinish::Length => "length",
        OpenAiFinish::ToolCalls => "tool_calls",
        OpenAiFinish::ContentFilter => "content_filter",
    }
}

/// Forward worker tokens as OpenAI SSE chunks.
#[allow(clippy::too_many_arguments)]
fn stream_response(
    generation: Generation,
    id: String,
    model: String,
    stop: Option<Stop>,
    include_usage: bool,
    mut recorder: TurnRecorder,
    ttft: Duration,
    token_timeout: Duration,
    // Held by the task until the stream ends: the session stays single-flight
    // for as long as the response body is alive.
    session_guard: OwnedMutexGuard<()>,
) -> Response {
    let created = now_secs();
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(32);

    tokio::spawn(async move {
        // Capture the guard so it lives exactly as long as this task.
        let _session_guard = session_guard;
        let mut generation = generation;
        let mut buffer = StopBuffer::new(stop.as_ref());
        let mut timeout = ttft;
        // Text actually emitted to the client, persisted on completion.
        let mut emitted = String::new();

        let _ = tx
            .send(Ok(sse_json(&role_chunk(
                &id,
                &model,
                created,
                include_usage,
            ))))
            .await;

        loop {
            match chat::next_event(&mut generation, timeout).await {
                PumpEvent::Started { .. } => timeout = token_timeout,
                PumpEvent::Token(token) => {
                    timeout = token_timeout;
                    let (text, stopped) = buffer.push(&token);
                    if !text.is_empty() {
                        emitted.push_str(&text);
                        if tx
                            .send(Ok(sse_json(
                                &ChatCompletionChunk::content(&id, &model, created, text)
                                    .with_include_usage(include_usage),
                            )))
                            .await
                            .is_err()
                        {
                            // The client went away; keep what it saw.
                            recorder
                                .finish(&emitted, MessageStatus::Partial, "cancelled", None, None)
                                .await;
                            break;
                        }
                    }
                    if stopped {
                        recorder
                            .finish(&emitted, MessageStatus::Complete, "stop", None, None)
                            .await;
                        let _ = tx
                            .send(Ok(sse_json(
                                &ChatCompletionChunk::finish(
                                    &id,
                                    &model,
                                    created,
                                    OpenAiFinish::Stop,
                                )
                                .with_include_usage(include_usage),
                            )))
                            .await;
                        break;
                    }
                }
                PumpEvent::Finished { usage, finish } => {
                    emit_tail(
                        &mut buffer,
                        &mut emitted,
                        &tx,
                        &id,
                        &model,
                        created,
                        include_usage,
                    )
                    .await;
                    recorder
                        .finish(
                            &emitted,
                            MessageStatus::Complete,
                            finish_name(finish),
                            Some(usage),
                            None,
                        )
                        .await;
                    // OpenAI order: the finish-reason chunk comes first, then
                    // the usage-only chunk right before `[DONE]`.
                    let _ = tx
                        .send(Ok(sse_json(
                            &ChatCompletionChunk::finish(&id, &model, created, finish)
                                .with_include_usage(include_usage),
                        )))
                        .await;
                    if include_usage {
                        let _ = tx
                            .send(Ok(sse_json(&ChatCompletionChunk::usage(
                                &id, &model, created, usage,
                            ))))
                            .await;
                    }
                    break;
                }
                PumpEvent::Failed { code, message } => {
                    emit_tail(
                        &mut buffer,
                        &mut emitted,
                        &tx,
                        &id,
                        &model,
                        created,
                        include_usage,
                    )
                    .await;
                    let body = worker_error_body(code, message);
                    recorder
                        .finish(
                            &emitted,
                            MessageStatus::Error,
                            "error",
                            None,
                            Some(&body.error.message),
                        )
                        .await;
                    let _ = tx.send(Ok(sse_json(&body))).await;
                    break;
                }
                PumpEvent::Timeout => {
                    emit_tail(
                        &mut buffer,
                        &mut emitted,
                        &tx,
                        &id,
                        &model,
                        created,
                        include_usage,
                    )
                    .await;
                    recorder
                        .finish(
                            &emitted,
                            MessageStatus::Error,
                            "timeout",
                            None,
                            Some("worker_timeout"),
                        )
                        .await;
                    let err = ErrorResponse::new(
                        "timeout",
                        "The worker did not answer in time.",
                        None,
                        Some("worker_timeout"),
                    );
                    let _ = tx.send(Ok(sse_json(&err))).await;
                    break;
                }
                PumpEvent::Disconnected => {
                    emit_tail(
                        &mut buffer,
                        &mut emitted,
                        &tx,
                        &id,
                        &model,
                        created,
                        include_usage,
                    )
                    .await;
                    recorder
                        .finish(
                            &emitted,
                            MessageStatus::Error,
                            "error",
                            None,
                            Some("worker_disconnected"),
                        )
                        .await;
                    let err = ErrorResponse::new(
                        "server_error",
                        "The worker connection closed before the request finished.",
                        None,
                        Some("worker_disconnected"),
                    );
                    let _ = tx.send(Ok(sse_json(&err))).await;
                    break;
                }
            }
        }

        // Dropping the generation below sends a Stop for anything still running.
        let _ = tx.send(Ok(Event::default().data(SSE_DONE))).await;
    });

    Sse::new(ReceiverStream::new(rx))
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// Send the held-back tail once the generation is over (no stop check left).
async fn emit_tail(
    buffer: &mut StopBuffer<'_>,
    emitted: &mut String,
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    id: &str,
    model: &str,
    created: u64,
    include_usage: bool,
) {
    let tail = buffer.flush();
    if tail.is_empty() {
        return;
    }
    emitted.push_str(&tail);
    let _ = tx
        .send(Ok(sse_json(
            &ChatCompletionChunk::content(id, model, created, tail)
                .with_include_usage(include_usage),
        )))
        .await;
}

/// Holds back the tail of the stream that could still become a stop sequence.
pub struct StopBuffer<'a> {
    stop: Option<&'a Stop>,
    pending: String,
    matched: Option<String>,
}

impl<'a> StopBuffer<'a> {
    pub fn new(stop: Option<&'a Stop>) -> Self {
        Self {
            stop,
            pending: String::new(),
            matched: None,
        }
    }

    /// The stop sequence matched by the last `push` that returned `true`.
    pub fn matched(&self) -> Option<&str> {
        self.matched.as_deref()
    }

    /// Feed a token; returns the safe output and whether a stop sequence was hit.
    pub fn push(&mut self, text: &str) -> (String, bool) {
        self.pending.push_str(text);
        let Some(stop) = self.stop else {
            return (std::mem::take(&mut self.pending), false);
        };
        if let Some(index) = stop.find(&self.pending) {
            let out = self.pending[..index].to_owned();
            self.matched = stop.matched(&self.pending);
            self.pending.clear();
            return (out, true);
        }
        let hold = stop.max_len().saturating_sub(1);
        let mut split = self.pending.len().saturating_sub(hold);
        while split < self.pending.len() && !self.pending.is_char_boundary(split) {
            split += 1;
        }
        let out = self.pending[..split].to_owned();
        self.pending = self.pending[split..].to_owned();
        (out, false)
    }

    /// Remaining text when the generation ends without a stop match.
    pub fn flush(&mut self) -> String {
        std::mem::take(&mut self.pending)
    }
}

fn role_chunk(id: &str, model: &str, created: u64, include_usage: bool) -> ChatCompletionChunk {
    let mut chunk = ChatCompletionChunk::new(id, model, created).with_include_usage(include_usage);
    chunk.choices.push(ChunkChoice {
        index: 0,
        delta: Delta {
            role: Some(Role::Assistant),
            ..Delta::default()
        },
        finish_reason: None,
    });
    chunk
}

fn sse_json<T: serde::Serialize>(value: &T) -> Event {
    Event::default().data(serde_json::to_string(value).expect("OpenAI types serialize"))
}

fn worker_error_body(error_code: i32, message: String) -> ErrorResponse {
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

fn now_secs() -> u64 {
    bicycle_protocol::time::now_unix()
}

pub(crate) fn openai_error(
    status: StatusCode,
    kind: &str,
    message: impl Into<String>,
    param: Option<&str>,
    code: Option<&str>,
) -> Response {
    (status, Json(ErrorResponse::new(kind, message, param, code))).into_response()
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
    type Rejection = Response;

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
                openai_error(
                    status,
                    "invalid_request_error",
                    err.body_text(),
                    None,
                    Some(code),
                )
            })
    }
}

/// The repository listing for phones and apps (same auth as model files).
///
/// Each entry carries the manifest fields, whether the PC has the file, the
/// router-relative download path and the external sources a phone can use
/// without the PC.
async fn list_repo_models(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    Json(serde_json::json!({ "models": state.repo.entries() })).into_response()
}

/// Serve a model's local logo image (a `logo` that is a file name).
///
/// Public on purpose: an `<img>` tag cannot send the bearer token, and a
/// logo is not sensitive. The manifest decides which file may be served.
async fn serve_model_logo(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    // A file shipped with the model wins.
    match state.repo.resolve_logo(&id) {
        Ok(Some(path)) => {
            return match tokio::fs::read(&path).await {
                Ok(bytes) => (
                    [
                        (header::CONTENT_TYPE, logo_content_type(&path)),
                        (header::CACHE_CONTROL, "public, max-age=3600"),
                        // An SVG opened directly must not run scripts.
                        (header::CONTENT_SECURITY_POLICY, "default-src 'none'"),
                        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                    ],
                    bytes,
                )
                    .into_response(),
                Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
            };
        }
        Ok(None) => {}
        Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }

    // Otherwise the builtin family mark (custom, not a brand logo).
    let Some(manifest) = state.repo.get(&id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let key = crate::logos::key(manifest.logo.as_deref(), manifest.family.as_deref());
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
            (header::CONTENT_SECURITY_POLICY, "default-src 'none'"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        crate::logos::builtin(key),
    )
        .into_response()
}

fn logo_content_type(path: &std::path::Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => "application/octet-stream",
    }
}

/// Serve a model file with single-range support.
async fn serve_model_file(
    State(state): State<AppState>,
    Path((id, file)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&state, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }

    let path = match state.repo.resolve_file(&id, &file) {
        Ok(path) => path,
        Err(err) => {
            let status = match &err {
                crate::repo::RepoError::ModelNotFound(_)
                | crate::repo::RepoError::FileMismatch { .. } => StatusCode::NOT_FOUND,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            return (status, err.to_string()).into_response();
        }
    };

    let mut file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    };
    let len = match file.metadata().await {
        Ok(meta) => meta.len(),
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    };

    let Some(range_header) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) else {
        return stream_full(file, len);
    };

    match parse_range(range_header, len) {
        Ok(range) => {
            if let Err(err) = file.seek(std::io::SeekFrom::Start(range.start)).await {
                return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response();
            }
            let body = Body::from_stream(ReaderStream::with_capacity(
                file.take(range.len()),
                FILE_STREAM_CHUNK,
            ));
            Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_LENGTH, range.len())
                .header(
                    header::CONTENT_RANGE,
                    format!("bytes {}-{}/{}", range.start, range.end, len),
                )
                .body(body)
                .expect("valid response")
        }
        Err(err) => (
            StatusCode::RANGE_NOT_SATISFIABLE,
            [(header::CONTENT_RANGE, format!("bytes */{len}"))],
            err.to_string(),
        )
            .into_response(),
    }
}

fn stream_full(file: tokio::fs::File, len: u64) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, len)
        .body(Body::from_stream(ReaderStream::with_capacity(
            file,
            FILE_STREAM_CHUNK,
        )))
        .expect("valid response")
}

/// Authorize the file server: the configured router token, or any paired
/// device token (phones download models with the token from pairing).
fn authorized(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(token) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        // Open only while nothing is configured (development).
        return state.config.auth_token.is_none() && state.api_keys.allows_anonymous();
    };

    if let Some(expected) = &state.config.auth_token
        && constant_time_eq(token, expected)
    {
        return true;
    }
    // Client keys may also be granted the file scope.
    if state
        .api_keys
        .verify(token)
        .is_some_and(|principal| principal.allows(SCOPE_FILES))
    {
        return true;
    }
    let registry = state.registry.lock().expect("registry poisoned");
    registry
        .iter()
        .any(|device| constant_time_eq(token, &device.token))
}

/// Inclusive byte range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
}

impl ByteRange {
    pub const fn len(&self) -> u64 {
        self.end - self.start + 1
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RangeError {
    #[error("malformed Range header")]
    Malformed,
    #[error("multiple ranges are not supported")]
    MultipleRanges,
    #[error("range not satisfiable")]
    Unsatisfiable,
}

/// Parse a single-range `Range: bytes=...` header against a file length.
///
/// Supports `bytes=start-end`, `bytes=start-` and `bytes=-suffix`.
pub fn parse_range(value: &str, len: u64) -> Result<ByteRange, RangeError> {
    if len == 0 {
        return Err(RangeError::Unsatisfiable);
    }
    let rest = value
        .trim()
        .strip_prefix("bytes=")
        .ok_or(RangeError::Malformed)?;
    if rest.contains(',') {
        return Err(RangeError::MultipleRanges);
    }
    let (start_s, end_s) = rest.split_once('-').ok_or(RangeError::Malformed)?;

    if start_s.is_empty() {
        // Suffix range: last N bytes.
        let suffix: u64 = end_s.trim().parse().map_err(|_| RangeError::Malformed)?;
        if suffix == 0 {
            return Err(RangeError::Unsatisfiable);
        }
        let start = len.saturating_sub(suffix);
        return Ok(ByteRange {
            start,
            end: len - 1,
        });
    }

    let start: u64 = start_s.trim().parse().map_err(|_| RangeError::Malformed)?;
    if start >= len {
        return Err(RangeError::Unsatisfiable);
    }
    let end = if end_s.trim().is_empty() {
        len - 1
    } else {
        end_s
            .trim()
            .parse::<u64>()
            .map_err(|_| RangeError::Malformed)?
            .min(len - 1)
    };
    if end < start {
        return Err(RangeError::Unsatisfiable);
    }
    Ok(ByteRange { start, end })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_closed_range() {
        assert_eq!(
            parse_range("bytes=0-99", 1000).unwrap(),
            ByteRange { start: 0, end: 99 }
        );
        assert_eq!(parse_range("bytes=10-19", 1000).unwrap().len(), 10);
    }

    #[test]
    fn parses_open_ended_range() {
        assert_eq!(
            parse_range("bytes=990-", 1000).unwrap(),
            ByteRange {
                start: 990,
                end: 999
            }
        );
    }

    #[test]
    fn parses_suffix_range() {
        assert_eq!(
            parse_range("bytes=-100", 1000).unwrap(),
            ByteRange {
                start: 900,
                end: 999
            }
        );
        assert_eq!(
            parse_range("bytes=-5000", 1000).unwrap(),
            ByteRange { start: 0, end: 999 }
        );
    }

    #[test]
    fn clamps_end_to_file_length() {
        assert_eq!(
            parse_range("bytes=0-999999", 1000).unwrap(),
            ByteRange { start: 0, end: 999 }
        );
    }

    #[test]
    fn rejects_bad_ranges() {
        assert_eq!(parse_range("items=0-1", 1000), Err(RangeError::Malformed));
        assert_eq!(
            parse_range("bytes=0-1,5-6", 1000),
            Err(RangeError::MultipleRanges)
        );
        assert_eq!(
            parse_range("bytes=1000-", 1000),
            Err(RangeError::Unsatisfiable)
        );
        assert_eq!(
            parse_range("bytes=5-4", 1000),
            Err(RangeError::Unsatisfiable)
        );
        assert_eq!(parse_range("bytes=-", 1000), Err(RangeError::Malformed));
        assert_eq!(parse_range("bytes=0-1", 0), Err(RangeError::Unsatisfiable));
    }

    #[test]
    fn stop_buffer_holds_back_partial_sequences() {
        let stop = Stop::One("END".into());
        let mut buffer = StopBuffer::new(Some(&stop));
        assert_eq!(buffer.push("hello E"), ("hello".to_owned(), false));
        assert_eq!(buffer.push("ND"), (" ".to_owned(), true));
    }

    #[test]
    fn stop_buffer_flushes_tail_when_generation_ends() {
        let stop = Stop::Many(vec!["STOP".into(), "HALT".into()]);
        let mut buffer = StopBuffer::new(Some(&stop));
        assert_eq!(buffer.push("abc"), (String::new(), false));
        assert_eq!(buffer.flush(), "abc");
    }

    #[test]
    fn stop_buffer_without_stop_passes_everything() {
        let mut buffer = StopBuffer::new(None);
        assert_eq!(buffer.push("abc"), ("abc".to_owned(), false));
    }

    #[test]
    fn stop_buffer_respects_utf8_boundaries() {
        let stop = Stop::One("END".into());
        let mut buffer = StopBuffer::new(Some(&stop));
        assert_eq!(buffer.push("你"), ("你".to_owned(), false));
    }
}
