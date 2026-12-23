//! Anthropic-compatible Messages API (`POST /v1/messages`).
//!
//! Same machinery as the OpenAI-compatible surface ([`crate::inference::chat`]): route,
//! place, stream and record. Only the wire shapes differ; this module stays
//! a thin adapter over the worker generation.

use std::{convert::Infallible, time::Duration};

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::sse::KeepAlive,
    response::{IntoResponse, Response, sse::Event, sse::Sse},
};
use bicycle_protocol::{
    anthropic::{
        ContentBlockDelta, ContentBlockStart, ErrorResponse as AnthropicError, MessageContent,
        MessageDelta, MessagesRequest, MessagesResponse, OutputUsage, ResponseBlock,
        Role as AnthropicRole, SSE_DONE, StopReason, StreamEvent, Usage,
    },
    openai::{FinishReason as OpenAiFinish, Stop},
    v1::{ChatMessage, ErrorCode, GenerateRequest, SamplingParams},
};
use serde_json::Value;
use tokio::sync::{OwnedMutexGuard, mpsc};
use tokio_stream::wrappers::ReceiverStream;

use crate::{
    api::sse::StopBuffer,
    config::ApiConfig,
    control::scheduler::RouteError,
    control::worker_link::{Generation, LinkError},
    conversations::store::MessageStatus,
    inference::chat::{self, AggregateError, ChatError, PumpEvent, TurnRecorder},
    inference::grammar,
    inference::tools::{self, Envelope, ToolChoice, ToolSpec},
    state::AppState,
};
/// `POST /v1/messages`: Anthropic-compatible chat, non-streaming or SSE.
pub async fn messages(State(state): State<AppState>, Json(req): Json<MessagesRequest>) -> Response {
    if state.repo.get(&req.model).is_none() {
        return api_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("model: {}", req.model),
        );
    }
    let tool_specs = match anthropic_tools(req.tools.as_ref()) {
        Ok(specs) => specs,
        Err(err) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                err.to_string(),
            );
        }
    };
    let tool_choice = match anthropic_tool_choice(req.tool_choice.as_ref(), &tool_specs) {
        Ok(choice) => choice,
        Err(err) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                err.to_string(),
            );
        }
    };
    if tool_specs.is_empty()
        && matches!(tool_choice, ToolChoice::Required | ToolChoice::Function(_))
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "`tool_choice` requires at least one tool",
        );
    }
    let tools_enabled = !tool_specs.is_empty() && tool_choice != ToolChoice::None;
    let grammar = tools_enabled.then(|| grammar::tool_envelope_grammar(&tool_specs, &tool_choice));

    // The Bicycle session extension wins, then the Anthropic user id; both
    // keep a conversation on one worker slot. Without either, "default".
    let explicit_session = req.session_id.is_some();
    let session_id = req
        .affinity()
        .map(str::to_owned)
        .unwrap_or_else(|| "default".into());

    let Some(session_guard) = state.runtimes.try_lock(&session_id).await else {
        return api_error(
            StatusCode::CONFLICT,
            "invalid_request_error",
            "another request is already running for this session",
        );
    };

    let streaming = req.is_streaming();
    let stop = req
        .stop_sequences
        .as_ref()
        .filter(|seqs| !seqs.is_empty())
        .map(|seqs| Stop::Many(seqs.clone()));
    let model = req.model.clone();
    let ttft = Duration::from_secs(state.config.api.ttft_timeout_secs);
    let token_timeout = Duration::from_secs(state.config.api.token_timeout_secs);

    // Replay stored history when the client sends only the new user message.
    let mut worker_request = to_worker_request(&req, &session_id, &state.config.api, grammar);
    if (explicit_session || req.metadata.is_some()) && req.messages.len() == 1 {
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
    let max_tokens = worker_request
        .sampling
        .as_ref()
        .map(|sampling| sampling.max_tokens)
        .unwrap_or(state.config.api.default_max_tokens);
    let mut history_budget =
        chat::history_budget(state.config.worker.default_ctx, max_tokens);
    if tools_enabled {
        history_budget = history_budget.saturating_sub(1024).max(256);
    }
    worker_request.messages =
        chat::fit_messages(std::mem::take(&mut worker_request.messages), history_budget);
    if tools_enabled {
        crate::inference::tools::prepend_protocol(&mut worker_request.messages, &tool_specs);
    }

    let mut recorder = TurnRecorder::new(
        state.sessions.clone(),
        session_id.clone(),
        model.clone(),
        String::new(),
        req.messages
            .iter()
            .rev()
            .find(|m| m.role == AnthropicRole::User)
            .map(|m| m.text()),
    );

    let dispatched =
        match chat::dispatch_chat(&state.inference(), &session_id, &worker_request).await {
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

    let id = format!("msg_{}", generation.request_id);
    if streaming {
        if tools_enabled {
            stream_tool_response(
                generation,
                id,
                model,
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
                recorder,
                ttft,
                token_timeout,
                session_guard,
            )
        }
    } else {
        match collect(generation, stop, ttft, token_timeout, &mut recorder).await {
            Ok(mut completion) => {
                let mut tool_use = None;
                if tools_enabled {
                    match tools::parse_envelope(&completion.text) {
                        Some(Envelope::Final(content)) => completion.text = content,
                        Some(Envelope::ToolCall { name, arguments }) => {
                            tool_use = Some((name, arguments));
                            completion.stop_reason = StopReason::ToolUse;
                        }
                        None => {}
                    }
                }
                let mut response = MessagesResponse::new(id, model, completion.usage);
                match tool_use {
                    Some((name, arguments)) => response.content.push(ResponseBlock::ToolUse {
                        id: format!("toolu_{}", bicycle_protocol::session::new_request_id()),
                        name,
                        input: arguments,
                    }),
                    None => response.content.push(ResponseBlock::text(completion.text)),
                }
                response.stop_reason = Some(completion.stop_reason);
                response.stop_sequence = completion.stop_sequence;
                Json(response).into_response()
            }
            Err(response) => response,
        }
    }
}

/// Map an Anthropic request onto the worker's generate request.
///
/// `tool_use` / `tool_result` blocks are flattened to the envelope text the
/// model itself produces, so history stays consistent with the grammar.
fn to_worker_request(
    req: &MessagesRequest,
    session_id: &str,
    api: &ApiConfig,
    grammar: Option<String>,
) -> GenerateRequest {
    let mut messages: Vec<ChatMessage> = Vec::with_capacity(req.messages.len() + 1);
    if let Some(system) = &req.system {
        let system = system.text();
        if !system.is_empty() {
            messages.push(ChatMessage {
                role: "system".into(),
                content: system,
            });
        }
    }
    messages.extend(req.messages.iter().map(|m| {
        ChatMessage {
            role: match m.role {
                AnthropicRole::User => "user",
                AnthropicRole::Assistant => "assistant",
            }
            .into(),
            content: worker_message_text(m),
        }
    }));
    GenerateRequest {
        session_id: session_id.to_owned(),
        model_id: req.model.clone(),
        messages,
        sampling: Some(SamplingParams {
            temperature: req.temperature.unwrap_or(api.sampling.temperature),
            top_p: req.top_p.unwrap_or(api.sampling.top_p),
            top_k: req.top_k.unwrap_or(api.sampling.top_k),
            repeat_penalty: api.sampling.repeat_penalty,
            seed: 0,
            max_tokens: req.max_tokens.unwrap_or(api.default_max_tokens),
        }),
        grammar_gbnf: grammar.unwrap_or_default(),
        chat_template_override: String::new(),
    }
}

/// Text of one message, including tool blocks.
fn worker_message_text(message: &bicycle_protocol::anthropic::Message) -> String {
    let MessageContent::Blocks(blocks) = &message.content else {
        return message.content.text();
    };
    let mut parts = Vec::new();
    for block in blocks {
        match block.kind.as_str() {
            "text" => {
                if let Some(text) = &block.text {
                    parts.push(text.clone());
                }
            }
            "tool_use" => {
                let name = block
                    .extra
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let input = block
                    .extra
                    .get("input")
                    .cloned()
                    .unwrap_or(Value::Object(Default::default()));
                parts.push(format!(
                    "{{\"action\":\"tool\",\"name\":\"{name}\",\"arguments\":{input}}}"
                ));
            }
            "tool_result" => {
                let content = block
                    .extra
                    .get("content")
                    .map(tool_result_text)
                    .unwrap_or_default();
                parts.push(format!("【工具结果】\n{content}"));
            }
            _ => {}
        }
    }
    parts.join("\n")
}

/// Anthropic tool_result content: a string or an array of text blocks.
fn tool_result_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

/// Parse Anthropic `tools` (`name`, `description`, `input_schema`).
fn anthropic_tools(value: Option<&Value>) -> Result<Vec<ToolSpec>, tools::ToolSpecError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let entries = value.as_array().ok_or(tools::ToolSpecError::NotArray)?;
    let mut specs: Vec<ToolSpec> = Vec::new();
    for entry in entries {
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or(tools::ToolSpecError::MissingToolName)?;
        if !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        {
            return Err(tools::ToolSpecError::InvalidName {
                name: name.to_owned(),
            });
        }
        if specs.iter().any(|spec| spec.name == name) {
            return Err(tools::ToolSpecError::DuplicateName {
                name: name.to_owned(),
            });
        }
        specs.push(ToolSpec {
            name: name.to_owned(),
            description: entry
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            parameters: entry
                .get("input_schema")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({ "type": "object" })),
        });
    }
    Ok(specs)
}

/// Parse Anthropic `tool_choice` (`auto`, `none`, `any`, `tool`).
fn anthropic_tool_choice(
    value: Option<&Value>,
    tools: &[ToolSpec],
) -> Result<ToolChoice, tools::ToolChoiceError> {
    let Some(value) = value else {
        return Ok(ToolChoice::Auto);
    };
    match value.get("type").and_then(Value::as_str).unwrap_or("auto") {
        "auto" => Ok(ToolChoice::Auto),
        "none" => Ok(ToolChoice::None),
        "any" => Ok(ToolChoice::Required),
        "tool" => {
            let name = value.get("name").and_then(Value::as_str).ok_or(
                tools::ToolChoiceError::MissingField {
                    field: "`tool_choice.name`",
                },
            )?;
            if !tools.iter().any(|tool| tool.name == name) {
                return Err(tools::ToolChoiceError::UnknownTool {
                    name: name.to_owned(),
                });
            }
            Ok(ToolChoice::Function(name.to_owned()))
        }
        other => Err(tools::ToolChoiceError::Unsupported {
            label: "`tool_choice.type`",
            value: other.to_owned(),
        }),
    }
}

/// Prepend stored history to the messages sent by the client.
fn merge_history(
    history: Vec<crate::conversations::store::StoredMessage>,
    messages: Vec<ChatMessage>,
) -> Vec<ChatMessage> {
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

/// Result of aggregating one worker generation.
struct Completion {
    text: String,
    usage: Usage,
    stop_reason: StopReason,
    stop_sequence: Option<String>,
}

/// Aggregate the worker stream into one non-streaming response.
async fn collect(
    mut generation: Generation,
    stop: Option<Stop>,
    ttft: Duration,
    token_timeout: Duration,
    recorder: &mut TurnRecorder,
) -> Result<Completion, Response> {
    let mut text = String::new();
    let mut timeout = ttft;

    let (usage, stop_reason, stop_sequence) = loop {
        match chat::next_event(&mut generation, timeout).await {
            PumpEvent::Started { .. } => timeout = token_timeout,
            PumpEvent::Token(token) => {
                timeout = token_timeout;
                text.push_str(&token);
            }
            PumpEvent::Finished { usage, finish } => {
                let reason = if finish == OpenAiFinish::Length {
                    StopReason::MaxTokens
                } else {
                    StopReason::EndTurn
                };
                break (
                    Usage::new(usage.prompt_tokens, usage.completion_tokens),
                    reason,
                    None,
                );
            }
            PumpEvent::Failed { code, message } => {
                recorder
                    .finish(&text, MessageStatus::Error, "error", None, Some(&message))
                    .await;
                return Err(worker_error(code, message));
            }
            PumpEvent::Timeout => {
                recorder
                    .finish(
                        &text,
                        MessageStatus::Error,
                        "timeout",
                        None,
                        Some("worker_timeout"),
                    )
                    .await;
                return Err(api_error(
                    StatusCode::GATEWAY_TIMEOUT,
                    "api_error",
                    "the worker did not answer in time",
                ));
            }
            PumpEvent::Disconnected => {
                recorder
                    .finish(
                        &text,
                        MessageStatus::Error,
                        "error",
                        None,
                        Some("worker_disconnected"),
                    )
                    .await;
                return Err(api_error(
                    StatusCode::BAD_GATEWAY,
                    "api_error",
                    "the worker connection closed before the request finished",
                ));
            }
        }
    };

    // A client stop sequence wins over the worker's own finish reason.
    let (stop_reason, stop_sequence) = if let Some(stop) = &stop
        && let Some(index) = stop.find(&text)
    {
        let sequence = stop.matched(&text);
        text.truncate(index);
        (StopReason::StopSequence, sequence)
    } else {
        (stop_reason, stop_sequence)
    };

    let finish = finish_name(stop_reason);
    let record_usage = openai_usage(usage);
    recorder
        .finish(
            &text,
            MessageStatus::Complete,
            finish,
            Some(record_usage),
            None,
        )
        .await;
    Ok(Completion {
        text,
        usage,
        stop_reason,
        stop_sequence,
    })
}

/// Forward worker tokens as Anthropic SSE events.
#[allow(clippy::too_many_arguments)]
fn stream_response(
    generation: Generation,
    id: String,
    model: String,
    stop: Option<Stop>,
    mut recorder: TurnRecorder,
    ttft: Duration,
    token_timeout: Duration,
    // Held by the task until the stream ends: the session stays single-flight
    // for as long as the response body is alive.
    session_guard: OwnedMutexGuard<()>,
) -> Response {
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(32);

    tokio::spawn(async move {
        // Capture the guard so it lives exactly as long as this task.
        let _session_guard = session_guard;
        let mut generation = generation;
        let mut buffer = StopBuffer::new(stop.as_ref());
        let mut timeout = ttft;
        let mut emitted = String::new();
        // Lazily opened so an error before any token emits no empty block.
        let mut message_started = false;
        let mut block_open = false;

        loop {
            match chat::next_event(&mut generation, timeout).await {
                PumpEvent::Started { prompt_tokens } => {
                    if !message_started {
                        timeout = token_timeout;
                        message_started = true;
                        send_event(
                            &tx,
                            &StreamEvent::MessageStart {
                                message: MessagesResponse::new(
                                    &id,
                                    &model,
                                    Usage::new(prompt_tokens, 1),
                                ),
                            },
                        )
                        .await;
                    }
                }
                PumpEvent::Token(token) => {
                    timeout = token_timeout;
                    if !message_started {
                        message_started = true;
                        send_event(
                            &tx,
                            &StreamEvent::MessageStart {
                                message: MessagesResponse::new(&id, &model, Usage::new(0, 1)),
                            },
                        )
                        .await;
                    }
                    if !block_open {
                        block_open = true;
                        send_event(
                            &tx,
                            &StreamEvent::ContentBlockStart {
                                index: 0,
                                content_block: ContentBlockStart::text(),
                            },
                        )
                        .await;
                    }
                    let (text, stopped) = buffer.push(&token);
                    if !text.is_empty() {
                        emitted.push_str(&text);
                        if !send_event(
                            &tx,
                            &StreamEvent::ContentBlockDelta {
                                index: 0,
                                delta: ContentBlockDelta::TextDelta { text },
                            },
                        )
                        .await
                        {
                            // The client went away; keep what it saw.
                            recorder
                                .finish(&emitted, MessageStatus::Partial, "cancelled", None, None)
                                .await;
                            break;
                        }
                    }
                    if stopped {
                        let sequence = buffer.matched().map(str::to_owned);
                        finish_stream(
                            &tx,
                            &mut block_open,
                            StopReason::StopSequence,
                            sequence,
                            Usage::new(0, 0),
                            &mut recorder,
                            &emitted,
                        )
                        .await;
                        break;
                    }
                }
                PumpEvent::Finished { usage, finish } => {
                    if !message_started {
                        // No token ever arrived; announce the message anyway.
                        send_event(
                            &tx,
                            &StreamEvent::MessageStart {
                                message: MessagesResponse::new(
                                    &id,
                                    &model,
                                    Usage::new(usage.prompt_tokens, 1),
                                ),
                            },
                        )
                        .await;
                    }
                    emit_tail(&mut buffer, &mut emitted, &tx, &mut block_open).await;
                    let reason = if finish == OpenAiFinish::Length {
                        StopReason::MaxTokens
                    } else {
                        StopReason::EndTurn
                    };
                    finish_stream(
                        &tx,
                        &mut block_open,
                        reason,
                        None,
                        Usage::new(usage.prompt_tokens, usage.completion_tokens),
                        &mut recorder,
                        &emitted,
                    )
                    .await;
                    break;
                }
                PumpEvent::Failed { message, .. } => {
                    fail_stream(
                        &mut buffer,
                        &mut emitted,
                        &tx,
                        &mut block_open,
                        &mut recorder,
                        &message,
                        &message,
                    )
                    .await;
                    break;
                }
                PumpEvent::Timeout => {
                    fail_stream(
                        &mut buffer,
                        &mut emitted,
                        &tx,
                        &mut block_open,
                        &mut recorder,
                        "worker_timeout",
                        "the worker did not answer in time",
                    )
                    .await;
                    break;
                }
                PumpEvent::Disconnected => {
                    fail_stream(
                        &mut buffer,
                        &mut emitted,
                        &tx,
                        &mut block_open,
                        &mut recorder,
                        "worker_disconnected",
                        "the worker connection closed before the request finished",
                    )
                    .await;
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

/// Buffered SSE for tool-enabled Anthropic turns: aggregate, parse the
/// envelope, then replay it as one text or `tool_use` block.
fn stream_tool_response(
    generation: Generation,
    id: String,
    model: String,
    mut recorder: TurnRecorder,
    ttft: Duration,
    token_timeout: Duration,
    session_guard: OwnedMutexGuard<()>,
) -> Response {
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);

    tokio::spawn(async move {
        let _session_guard = session_guard;
        let mut generation = generation;
        match chat::aggregate(&mut generation, None, ttft, token_timeout).await {
            Ok(aggregated) => {
                let usage = aggregated
                    .usage
                    .map(|usage| Usage::new(usage.prompt_tokens, usage.completion_tokens))
                    .unwrap_or(Usage::new(0, 0));
                let _ = send_event(
                    &tx,
                    &StreamEvent::MessageStart {
                        message: MessagesResponse::new(&id, &model, usage),
                    },
                )
                .await;

                let mut text = aggregated.text;
                let mut stop_reason = if aggregated.finish == OpenAiFinish::Length {
                    StopReason::MaxTokens
                } else {
                    StopReason::EndTurn
                };
                let mut tool_use = None;
                match tools::parse_envelope(&text) {
                    Some(Envelope::Final(content)) => text = content,
                    Some(Envelope::ToolCall { name, arguments }) => {
                        tool_use = Some((name, arguments));
                        stop_reason = StopReason::ToolUse;
                        text.clear();
                    }
                    None => {}
                }

                match tool_use {
                    Some((name, arguments)) => {
                        let _ = send_event(
                            &tx,
                            &StreamEvent::ContentBlockStart {
                                index: 0,
                                content_block: ContentBlockStart::ToolUse {
                                    id: format!(
                                        "toolu_{}",
                                        bicycle_protocol::session::new_request_id()
                                    ),
                                    name,
                                    input: serde_json::json!({}),
                                },
                            },
                        )
                        .await;
                        let _ = send_event(
                            &tx,
                            &StreamEvent::ContentBlockDelta {
                                index: 0,
                                delta: ContentBlockDelta::InputJsonDelta {
                                    partial_json: arguments.to_string(),
                                },
                            },
                        )
                        .await;
                    }
                    None => {
                        let _ = send_event(
                            &tx,
                            &StreamEvent::ContentBlockStart {
                                index: 0,
                                content_block: ContentBlockStart::text(),
                            },
                        )
                        .await;
                        if !text.is_empty() {
                            let _ = send_event(
                                &tx,
                                &StreamEvent::ContentBlockDelta {
                                    index: 0,
                                    delta: ContentBlockDelta::TextDelta { text: text.clone() },
                                },
                            )
                            .await;
                        }
                    }
                }
                let _ = send_event(&tx, &StreamEvent::ContentBlockStop { index: 0 }).await;
                recorder
                    .finish(
                        &text,
                        MessageStatus::Complete,
                        finish_name(stop_reason),
                        Some(openai_usage(usage)),
                        None,
                    )
                    .await;
                let _ = send_event(
                    &tx,
                    &StreamEvent::MessageDelta {
                        delta: MessageDelta {
                            stop_reason: Some(stop_reason),
                            stop_sequence: None,
                        },
                        usage: OutputUsage::new(0, usage.output_tokens),
                    },
                )
                .await;
                let _ = send_event(&tx, &StreamEvent::MessageStop).await;
            }
            Err(AggregateError::Worker { message, .. }) => {
                recorder
                    .finish("", MessageStatus::Error, "error", None, Some(&message))
                    .await;
                let _ = send_event(
                    &tx,
                    &StreamEvent::Error {
                        error: bicycle_protocol::anthropic::ErrorDetail::new("api_error", message),
                    },
                )
                .await;
            }
            Err(AggregateError::Timeout { .. }) => {
                recorder
                    .finish(
                        "",
                        MessageStatus::Error,
                        "timeout",
                        None,
                        Some("worker_timeout"),
                    )
                    .await;
                let _ = send_event(
                    &tx,
                    &StreamEvent::Error {
                        error: bicycle_protocol::anthropic::ErrorDetail::new(
                            "api_error",
                            "the worker did not answer in time",
                        ),
                    },
                )
                .await;
            }
            Err(AggregateError::Disconnected { .. }) => {
                recorder
                    .finish(
                        "",
                        MessageStatus::Error,
                        "error",
                        None,
                        Some("worker_disconnected"),
                    )
                    .await;
                let _ = send_event(
                    &tx,
                    &StreamEvent::Error {
                        error: bicycle_protocol::anthropic::ErrorDetail::new(
                            "api_error",
                            "the worker connection closed before the request finished",
                        ),
                    },
                )
                .await;
            }
        }
        let _ = tx.send(Ok(Event::default().data(SSE_DONE))).await;
    });

    Sse::new(ReceiverStream::new(rx))
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// Send one named SSE event; false when the client is gone.
async fn send_event(tx: &mpsc::Sender<Result<Event, Infallible>>, event: &StreamEvent) -> bool {
    let data = serde_json::to_string(event).expect("Anthropic events serialize");
    tx.send(Ok(Event::default().event(event.event_name()).data(data)))
        .await
        .is_ok()
}

/// Send the held-back tail as content deltas once the generation is over.
async fn emit_tail(
    buffer: &mut StopBuffer<'_>,
    emitted: &mut String,
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    block_open: &mut bool,
) {
    let tail = buffer.flush();
    if tail.is_empty() {
        return;
    }
    if !*block_open {
        *block_open = true;
        let _ = send_event(
            tx,
            &StreamEvent::ContentBlockStart {
                index: 0,
                content_block: ContentBlockStart::text(),
            },
        )
        .await;
    }
    emitted.push_str(&tail);
    let _ = send_event(
        tx,
        &StreamEvent::ContentBlockDelta {
            index: 0,
            delta: ContentBlockDelta::TextDelta { text: tail },
        },
    )
    .await;
}

/// Close the content block and the message for a finished generation.
#[allow(clippy::too_many_arguments)]
async fn finish_stream(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    block_open: &mut bool,
    stop_reason: StopReason,
    stop_sequence: Option<String>,
    usage: Usage,
    recorder: &mut TurnRecorder,
    emitted: &str,
) {
    if *block_open {
        let _ = send_event(tx, &StreamEvent::ContentBlockStop { index: 0 }).await;
    }
    let finish = finish_name(stop_reason);
    let record_usage = openai_usage(usage);
    recorder
        .finish(
            emitted,
            MessageStatus::Complete,
            finish,
            Some(record_usage),
            None,
        )
        .await;
    let _ = send_event(
        tx,
        &StreamEvent::MessageDelta {
            delta: MessageDelta {
                stop_reason: Some(stop_reason),
                stop_sequence,
            },
            usage: OutputUsage::new(0, usage.output_tokens),
        },
    )
    .await;
    let _ = send_event(tx, &StreamEvent::MessageStop).await;
}

/// Emit whatever tail is safe, then an `error` event and record the failure.
async fn fail_stream(
    buffer: &mut StopBuffer<'_>,
    emitted: &mut String,
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    block_open: &mut bool,
    recorder: &mut TurnRecorder,
    record_error: &str,
    message: &str,
) {
    emit_tail(buffer, emitted, tx, block_open).await;
    if *block_open {
        let _ = send_event(tx, &StreamEvent::ContentBlockStop { index: 0 }).await;
    }
    recorder
        .finish(
            emitted,
            MessageStatus::Error,
            "error",
            None,
            Some(record_error),
        )
        .await;
    let _ = send_event(
        tx,
        &StreamEvent::Error {
            error: bicycle_protocol::anthropic::ErrorDetail::new("api_error", message),
        },
    )
    .await;
}

fn finish_name(reason: StopReason) -> &'static str {
    match reason {
        StopReason::EndTurn => "end_turn",
        StopReason::MaxTokens => "max_tokens",
        StopReason::StopSequence => "stop_sequence",
        StopReason::ToolUse => "tool_use",
    }
}

/// The recorder persists the shared OpenAI usage shape.
fn openai_usage(usage: Usage) -> bicycle_protocol::openai::Usage {
    bicycle_protocol::openai::Usage::new(usage.input_tokens, usage.output_tokens)
}

/// Map a worker error code onto an Anthropic error response.
fn worker_error(error_code: i32, message: String) -> Response {
    let (status, kind) = match ErrorCode::try_from(error_code) {
        Ok(ErrorCode::Unauthorized) => (StatusCode::UNAUTHORIZED, "authentication_error"),
        Ok(ErrorCode::ModelNotPresent) => (StatusCode::NOT_FOUND, "not_found_error"),
        Ok(ErrorCode::QueueFull) => (StatusCode::TOO_MANY_REQUESTS, "rate_limit_error"),
        Ok(ErrorCode::ContextOverflow | ErrorCode::Protocol) => {
            (StatusCode::BAD_REQUEST, "invalid_request_error")
        }
        Ok(
            ErrorCode::ModelSwitching
            | ErrorCode::OutOfMemory
            | ErrorCode::ThermalLimit
            | ErrorCode::BatteryLow
            | ErrorCode::SyncFailed,
        ) => (StatusCode::SERVICE_UNAVAILABLE, "overloaded_error"),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "api_error"),
    };
    api_error(
        status,
        kind,
        format!("{message} (worker code {error_code})"),
    )
}

/// Map a placement failure onto the Anthropic error shape.
fn chat_error_response(err: ChatError) -> Response {
    match err {
        ChatError::Worker { code, message } => worker_error(code, message),
        ChatError::Route(
            RouteError::NoWorkerForModel(_)
            | RouteError::AllWorkersUnhealthy(_)
            | RouteError::AllWorkersBusy(_),
        ) => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "overloaded_error",
            err.to_string(),
        ),
        ChatError::Link(LinkError::Offline(_)) => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "overloaded_error",
            err.to_string(),
        ),
        ChatError::Link(LinkError::Busy(_)) => api_error(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            err.to_string(),
        ),
        ChatError::Load(_) | ChatError::LoadTimeout => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "overloaded_error",
            err.to_string(),
        ),
        ChatError::Timeout => api_error(StatusCode::GATEWAY_TIMEOUT, "api_error", err.to_string()),
        ChatError::Disconnected => api_error(StatusCode::BAD_GATEWAY, "api_error", err.to_string()),
    }
}

fn api_error(status: StatusCode, kind: &str, message: impl Into<String>) -> Response {
    (status, Json(AnthropicError::new(kind, message.into()))).into_response()
}
