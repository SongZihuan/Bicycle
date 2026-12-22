//! `POST /v1/chat/completions` (OpenAI-compatible, SSE and tool envelopes).

use crate::inference::chat::PumpEvent;
use std::{convert::Infallible, time::Duration};

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use bicycle_protocol::{
    openai::{
        AssistantMessage, ChatChoice, ChatCompletionChunk, ChatCompletionRequest,
        ChatCompletionResponse, ChunkChoice, Delta, ErrorResponse, FinishReason as OpenAiFinish,
        Role, SSE_DONE, Stop,
    },
    v1::{ChatMessage, GenerateRequest, SamplingParams},
};
use tokio::sync::{OwnedMutexGuard, mpsc};
use tokio_stream::wrappers::ReceiverStream;

use crate::{
    agent::{
        self,
        tools::{self, Envelope, ToolChoice},
    },
    api::{
        OpenAiJson,
        errors::{chat_error_response, openai_error, worker_error, worker_error_body},
        sse::{StopBuffer, sse_json},
    },
    config::ApiConfig,
    control::worker_link::Generation,
    conversations::store::{MessageStatus, StoredMessage},
    inference::chat::{self, TurnRecorder},
    inference::{grammar, routing},
    state::AppState,
};

/// OpenAI-compatible chat completions backed by a connected worker.
pub async fn chat_completions(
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
        match routing::resolve(&state.inference(), &text, &req.model).await {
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
                    err.to_string(),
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
        Err(err) => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                err.to_string(),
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
        Err(err) => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                err.to_string(),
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
        Err(err) => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                err.to_string(),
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
                tracing::error!(%err, session_id, "cannot load conversation session");
                return openai_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "server_error",
                    "Internal server error.",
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
        tools::prepend_protocol(&mut worker_request.messages, &tool_specs);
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
        &state.inference(),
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

/// Failure to build a GBNF grammar from `response_format`.
#[derive(Debug, thiserror::Error)]
enum ResponseFormatError {
    #[error("`json_schema` is required")]
    MissingSchema,
    #[error("invalid JSON schema: {0}")]
    Schema(#[from] grammar::GrammarError),
    #[error("unsupported `response_format.type` {ty:?}")]
    UnsupportedType { ty: String },
}

/// Worker grammar implied by the OpenAI `response_format` field.
fn response_format_grammar(
    format: Option<&serde_json::Value>,
) -> Result<Option<String>, ResponseFormatError> {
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
                .ok_or(ResponseFormatError::MissingSchema)?;
            grammar::json_schema_grammar(schema)
                .map(Some)
                .map_err(ResponseFormatError::Schema)
        }
        Some(other) => Err(ResponseFormatError::UnsupportedType {
            ty: other.to_owned(),
        }),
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

pub(crate) fn now_secs() -> u64 {
    bicycle_protocol::time::now_unix()
}
