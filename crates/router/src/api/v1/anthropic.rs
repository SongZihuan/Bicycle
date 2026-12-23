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
        self as wire, ContentBlockParam, MessageContentParam, MessageCountTokensParams,
        MessageCreateParams, MessageParam, MessageStreamEvent, StopReason,
        ToolResultBlockParamContent, Usage, error_event_value, error_response,
        event_content_block_stop, event_input_json_delta, event_message_delta, event_message_start,
        event_message_stop, event_text_delta, event_text_start, event_tool_use_start, message_role,
        message_text, new_message, system_text, text_block, tool_use_block,
        usage as anthropic_usage,
    },
    openai::{FinishReason as OpenAiFinish, Stop, stop_find, stop_matched},
    v1::{ChatMessage, ErrorCode, GenerateRequest, SamplingParams},
};
use serde_json::Value;
use tokio::sync::{OwnedMutexGuard, mpsc};
use tokio_stream::wrappers::ReceiverStream;

use crate::{
    api::{AnthropicJson, sse::StopBuffer},
    config::ApiConfig,
    config::UpstreamKind,
    control::nodes::scheduler::RouteError,
    control::nodes::worker_link::{Generation, LinkError},
    conversations::store::MessageStatus,
    inference::chat::{self, ChatError, PumpEvent, TurnRecorder},
    inference::grammar,
    inference::routing,
    inference::tool_stream::{EnvelopeStreamEvent, ToolEnvelopeStream},
    inference::tools::{self, ToolChoice, ToolReply, ToolSpec},
    inference::upstream,
    state::AppState,
};
/// `POST /v1/messages`: Anthropic-compatible chat, non-streaming or SSE.
pub async fn messages(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    crate::api::MessagesJson(mut req, streaming): crate::api::MessagesJson,
) -> Response {
    let anthropic_hints = upstream::AnthropicHeaderHints::from_headers(&headers);
    // `"model": "auto"` resolves through `[routing]` to a local model or upstream.
    let mut preferred_device = None;
    if req.model.as_str() == routing::AUTO_MODEL {
        let text = req
            .messages
            .iter()
            .rev()
            .find(|m| message_role(m) == "user")
            .map(message_text)
            .unwrap_or_default();
        match routing::resolve(&state.inference(), &text, req.model.as_str()).await {
            Ok(Some(decision)) => {
                tracing::info!(
                    target: "bicycle::routing",
                    intent = %decision.intent,
                    model = %decision.model,
                    classifier = decision.classifier,
                    "routed request"
                );
                req.model = decision.model.clone().into();
                preferred_device = decision.device;
            }
            Ok(None) => {}
            Err(err) => {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    err.to_string(),
                );
            }
        }
    }
    let model = req.model.as_str().to_owned();
    let fallback = match upstream::resolve_target(&state.config.upstreams, &state.repo, &model) {
        upstream::ModelTarget::Upstream(provider) => {
            let upstream_model = provider.upstream_model(&model);
            return upstream::messages(
                provider,
                &req,
                streaming,
                &upstream_model,
                &model,
                state.config.api.default_max_tokens,
                Some(&anthropic_hints),
            )
            .await;
        }
        upstream::ModelTarget::Unknown => {
            return api_error(
                StatusCode::NOT_FOUND,
                "not_found_error",
                format!("model: {model}"),
            );
        }
        upstream::ModelTarget::Local { fallback } => fallback,
    };
    if let Some(kind) = unsupported_local_block_kind(&req) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            format!("`{kind}` content blocks are not supported by local text-only models"),
        );
    }
    let tools_value = req
        .tools
        .as_ref()
        .and_then(|tools| serde_json::to_value(tools).ok());
    let tool_specs = match anthropic_tools(tools_value.as_ref()) {
        Ok(specs) => specs,
        Err(err) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                err.to_string(),
            );
        }
    };
    let tool_choice_value = req
        .tool_choice
        .as_ref()
        .and_then(|choice| serde_json::to_value(choice).ok());
    let tool_choice = match anthropic_tool_choice(tool_choice_value.as_ref(), &tool_specs) {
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
    let allow_parallel = !tool_choice_value
        .as_ref()
        .and_then(|value| value.get("disable_parallel_tool_use"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let grammar = tools_enabled
        .then(|| grammar::router_tool_grammar(&tool_specs, &tool_choice, allow_parallel));

    // Anthropic `metadata.user_id` pins a persisted session; unkeyed requests
    // are stateless (no shared lock, no session rows).
    let affinity = wire::affinity(&req).map(str::to_owned);
    let explicit_session = affinity.is_some();
    let session_id = affinity
        .clone()
        .unwrap_or_else(|| format!("http-{}", bicycle_protocol::session::new_request_id()));
    let overrides = match wire::sampling_overrides(&req) {
        Ok(overrides) => overrides,
        Err(message) => {
            return api_error(StatusCode::BAD_REQUEST, "invalid_request_error", message);
        }
    };

    let ttft = Duration::from_secs(state.config.api.ttft_timeout_secs);
    let token_timeout = Duration::from_secs(state.config.api.token_timeout_secs);
    let session_guard = match affinity.as_deref() {
        Some(key) => match state.runtimes.lock_timeout(key, ttft + token_timeout).await {
            Some(guard) => Some(guard),
            None => {
                return api_error(
                    StatusCode::CONFLICT,
                    "invalid_request_error",
                    "another request is already running for this session",
                );
            }
        },
        None => None,
    };

    let stop = req
        .stop_sequences
        .as_ref()
        .filter(|seqs| !seqs.is_empty())
        .map(|seqs| Stop::StringArray(seqs.clone()));

    // Replay stored history when the client sends only the new user message.
    let mut worker_request = to_worker_request(
        &req,
        &overrides,
        &model,
        &session_id,
        &state.config.api,
        grammar,
    );
    if explicit_session && req.messages.len() == 1 {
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
    let mut history_budget = chat::history_budget(state.config.worker.default_ctx, max_tokens);
    if tools_enabled {
        history_budget = history_budget.saturating_sub(1024).max(256);
    }
    worker_request.messages =
        chat::fit_messages(std::mem::take(&mut worker_request.messages), history_budget);
    if tools_enabled {
        tools::prepend_protocol(&mut worker_request.messages, &tool_specs, allow_parallel);
    }

    let recorder_user_text = req
        .messages
        .iter()
        .rev()
        .find(|m| message_role(m) == "user")
        .map(message_text);
    let mut recorder = if explicit_session {
        TurnRecorder::new(
            state.sessions.clone(),
            session_id.clone(),
            model.clone(),
            String::new(),
            recorder_user_text,
        )
    } else {
        TurnRecorder::stateless(
            state.sessions.clone(),
            session_id.clone(),
            model.clone(),
            recorder_user_text,
        )
    };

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
            if let Some(provider) = fallback
                && upstream::can_fallback_to_upstream(&err)
            {
                drop(recorder);
                let upstream_model = provider.upstream_model(&model);
                return upstream::messages(
                    provider,
                    &req,
                    streaming,
                    &upstream_model,
                    &model,
                    state.config.api.default_max_tokens,
                    Some(&anthropic_hints),
                )
                .await;
            }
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
    if !explicit_session {
        // Stateless requests do not retain cross-request scheduler affinity.
        state.scheduler.lock().await.release_session(&session_id);
    }
    let generation = dispatched.generation;

    let id = format!("msg_{}", generation.request_id);
    if streaming {
        if tools_enabled {
            stream_tool_response(
                generation,
                id,
                model,
                stop,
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
                let mut tools_reply = None;
                if tools_enabled {
                    match tools::parse_tool_reply(&completion.text, allow_parallel) {
                        Some(ToolReply::Final(content)) => completion.text = content,
                        Some(ToolReply::Tools(calls)) => {
                            tools_reply = Some(calls);
                            completion.stop_reason = StopReason::ToolUse;
                        }
                        None => {}
                    }
                }
                let mut content_blocks = Vec::with_capacity(1);
                match tools_reply {
                    Some(calls) => {
                        for call in calls {
                            content_blocks.push(tool_use_block(
                                &format!("toolu_{}", bicycle_protocol::session::new_request_id()),
                                &call.name,
                                call.arguments,
                            ));
                        }
                    }
                    None => content_blocks.push(text_block(completion.text)),
                }
                let response = new_message(
                    &id,
                    &model,
                    content_blocks,
                    Some(completion.stop_reason),
                    completion.stop_sequence,
                    &completion.usage,
                );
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
    req: &MessageCreateParams,
    overrides: &wire::SamplingOverrides,
    model_id: &str,
    session_id: &str,
    api: &ApiConfig,
    grammar: Option<String>,
) -> GenerateRequest {
    let mut messages: Vec<ChatMessage> = Vec::with_capacity(req.messages.len() + 1);
    if let Some(system) = &req.system {
        let system = system_text(system);
        if !system.is_empty() {
            messages.push(ChatMessage {
                role: "system".into(),
                content: system,
            });
        }
    }
    messages.extend(req.messages.iter().map(|m| ChatMessage {
        role: message_role(m).into(),
        content: worker_message_text(m),
    }));
    GenerateRequest {
        session_id: session_id.to_owned(),
        model_id: model_id.to_owned(),
        messages,
        sampling: Some(SamplingParams {
            temperature: overrides
                .temperature
                .map_or(api.sampling.temperature, |v| v as f32),
            top_p: overrides.top_p.map_or(api.sampling.top_p, |v| v as f32),
            top_k: overrides.top_k.unwrap_or(api.sampling.top_k),
            repeat_penalty: api.sampling.repeat_penalty,
            seed: 0,
            max_tokens: u32::try_from(req.max_tokens)
                .ok()
                .filter(|n| *n > 0)
                .unwrap_or(api.default_max_tokens),
        }),
        grammar_gbnf: grammar.unwrap_or_default(),
        chat_template_override: String::new(),
    }
}

/// Content block kind unsupported on local text-only workers (`image` / `document`).
fn unsupported_local_block_kind(params: &MessageCreateParams) -> Option<&'static str> {
    for message in &params.messages {
        let Some(content) = message.content() else {
            continue;
        };
        let MessageContentParam::Blocks(blocks) = &*content else {
            continue;
        };
        for block in blocks {
            match block {
                ContentBlockParam::Image(_) => return Some("image"),
                ContentBlockParam::Document(_) => return Some("document"),
                _ => {}
            }
        }
    }
    None
}

/// Text of one message, including tool blocks.
fn worker_message_text(message: &MessageParam) -> String {
    let Some(content) = message.content() else {
        return String::new();
    };
    let MessageContentParam::Blocks(blocks) = &*content else {
        return message_text(message);
    };
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            ContentBlockParam::Text(text) => parts.push(text.text.clone()),
            ContentBlockParam::ToolUse(tool) => {
                let name = &tool.name;
                let input = &tool.input;
                parts.push(format!(
                    "{{\"action\":\"tool\",\"name\":\"{name}\",\"arguments\":{input}}}"
                ));
            }
            ContentBlockParam::ToolResult(result) => {
                let content = match result.content.as_ref() {
                    Some(ToolResultBlockParamContent::Text(text)) => text.clone(),
                    Some(other) => serde_json::to_value(other)
                        .ok()
                        .map(|value| tool_result_text(&value))
                        .unwrap_or_default(),
                    None => String::new(),
                };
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
                    anthropic_usage(usage.prompt_tokens as i64, usage.completion_tokens as i64),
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
        && let Some(index) = stop_find(stop, &text)
    {
        let sequence = stop_matched(stop, &text);
        text.truncate(index);
        (StopReason::StopSequence, sequence)
    } else {
        (stop_reason, stop_sequence)
    };

    let finish = finish_name(&stop_reason);
    let record_usage = openai_usage(&usage);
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
    session_guard: Option<OwnedMutexGuard<()>>,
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
                            &event_message_start(&new_message(
                                &id,
                                &model,
                                Vec::new(),
                                None,
                                None,
                                &anthropic_usage(prompt_tokens as i64, 1),
                            )),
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
                            &event_message_start(&new_message(
                                &id,
                                &model,
                                Vec::new(),
                                None,
                                None,
                                &anthropic_usage(0, 1),
                            )),
                        )
                        .await;
                    }
                    if !block_open {
                        block_open = true;
                        send_event(&tx, &event_text_start(0)).await;
                    }
                    let (text, stopped) = buffer.push(&token);
                    if !text.is_empty() {
                        emitted.push_str(&text);
                        if !send_event(&tx, &event_text_delta(0, text)).await {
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
                            anthropic_usage(0, 0),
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
                            &event_message_start(&new_message(
                                &id,
                                &model,
                                Vec::new(),
                                None,
                                None,
                                &anthropic_usage(usage.prompt_tokens as i64, 1),
                            )),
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
                        anthropic_usage(usage.prompt_tokens as i64, usage.completion_tokens as i64),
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
    });

    Sse::new(ReceiverStream::new(rx))
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// Real-time SSE for tool-enabled Anthropic turns: parses the envelope as
/// tokens arrive and emits `text` / `tool_use` content blocks with proper
/// Anthropic block indices and `input_json_delta` fragments. Never sends
/// `[DONE]` (Anthropic streams end with `message_stop`).
#[allow(clippy::too_many_arguments)]
fn stream_tool_response(
    generation: Generation,
    id: String,
    model: String,
    stop: Option<Stop>,
    mut recorder: TurnRecorder,
    ttft: Duration,
    token_timeout: Duration,
    session_guard: Option<OwnedMutexGuard<()>>,
) -> Response {
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(32);

    tokio::spawn(async move {
        let _session_guard = session_guard;
        let mut generation = generation;
        let mut buffer = StopBuffer::new(stop.as_ref());
        let mut parser = ToolEnvelopeStream::new();
        let mut timeout = ttft;
        let mut input_tokens = 0u32;
        let mut message_started = false;
        let mut next_block_index = 0i64;
        let mut open_block: Option<AnthropicOpenBlock> = None;
        let mut recorded_text = String::new();
        let mut tool_names: Vec<String> = Vec::new();

        'stream: loop {
            match chat::next_event(&mut generation, timeout).await {
                PumpEvent::Started { prompt_tokens } => {
                    timeout = token_timeout;
                    input_tokens = prompt_tokens;
                }
                PumpEvent::Token(token) => {
                    timeout = token_timeout;
                    let (text, stopped) = buffer.push(&token);
                    let mut parsed = parser.push(&text);
                    if stopped {
                        let tail = buffer.flush();
                        parsed.extend(parser.push(&tail));
                        parsed.extend(parser.finish());
                    }
                    if !emit_anthropic_envelope(
                        &tx,
                        parsed,
                        &id,
                        &model,
                        input_tokens,
                        &mut message_started,
                        &mut next_block_index,
                        &mut open_block,
                        &mut recorded_text,
                        &mut tool_names,
                    )
                    .await
                    {
                        recorder
                            .finish(
                                &recorded_text,
                                MessageStatus::Partial,
                                "cancelled",
                                None,
                                None,
                            )
                            .await;
                        return;
                    }
                    if stopped {
                        let sequence = buffer.matched().map(str::to_owned);
                        finish_anthropic_tool_stream(
                            &tx,
                            &id,
                            &model,
                            input_tokens,
                            &mut message_started,
                            &mut next_block_index,
                            &mut open_block,
                            StopReason::StopSequence,
                            sequence,
                            anthropic_usage(input_tokens as i64, 0),
                            &mut recorder,
                            &recorded_text,
                            &tool_names,
                        )
                        .await;
                        return;
                    }
                }
                PumpEvent::Finished { usage, finish } => {
                    let tail = buffer.flush();
                    let mut parsed = parser.push(&tail);
                    parsed.extend(parser.finish());
                    let _ = emit_anthropic_envelope(
                        &tx,
                        parsed,
                        &id,
                        &model,
                        input_tokens,
                        &mut message_started,
                        &mut next_block_index,
                        &mut open_block,
                        &mut recorded_text,
                        &mut tool_names,
                    )
                    .await;
                    let reason = if parser.has_tool_calls() {
                        StopReason::ToolUse
                    } else if finish == OpenAiFinish::Length {
                        StopReason::MaxTokens
                    } else {
                        StopReason::EndTurn
                    };
                    finish_anthropic_tool_stream(
                        &tx,
                        &id,
                        &model,
                        usage.prompt_tokens,
                        &mut message_started,
                        &mut next_block_index,
                        &mut open_block,
                        reason,
                        None,
                        anthropic_usage(usage.prompt_tokens as i64, usage.completion_tokens as i64),
                        &mut recorder,
                        &recorded_text,
                        &tool_names,
                    )
                    .await;
                    break 'stream;
                }
                PumpEvent::Failed { message, .. } => {
                    fail_anthropic_tool_stream(
                        &tx,
                        &message_started,
                        &mut open_block,
                        &mut recorder,
                        &recorded_text,
                        "error",
                        &message,
                    )
                    .await;
                    break 'stream;
                }
                PumpEvent::Timeout => {
                    fail_anthropic_tool_stream(
                        &tx,
                        &message_started,
                        &mut open_block,
                        &mut recorder,
                        &recorded_text,
                        "timeout",
                        "the worker did not answer in time",
                    )
                    .await;
                    break 'stream;
                }
                PumpEvent::Disconnected => {
                    fail_anthropic_tool_stream(
                        &tx,
                        &message_started,
                        &mut open_block,
                        &mut recorder,
                        &recorded_text,
                        "error",
                        "the worker connection closed before the request finished",
                    )
                    .await;
                    break 'stream;
                }
            }
        }
    });

    Sse::new(ReceiverStream::new(rx))
        .keep_alive(KeepAlive::default())
        .into_response()
}

enum AnthropicOpenBlock {
    Text { index: i64 },
    Tool { index: i64, args: String },
}

async fn ensure_anthropic_message_start(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    id: &str,
    model: &str,
    input_tokens: u32,
    message_started: &mut bool,
) -> bool {
    if *message_started {
        return true;
    }
    *message_started = true;
    send_event(
        tx,
        &event_message_start(&new_message(
            id,
            model,
            Vec::new(),
            None,
            None,
            &anthropic_usage(input_tokens as i64, 0),
        )),
    )
    .await
}

async fn close_anthropic_block(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    open_block: &mut Option<AnthropicOpenBlock>,
) -> bool {
    match open_block.take() {
        Some(AnthropicOpenBlock::Text { index }) => {
            send_event(tx, &event_content_block_stop(index)).await
        }
        Some(AnthropicOpenBlock::Tool { index, mut args }) => {
            if args.is_empty() {
                args = "{}".into();
                if !send_event(tx, &event_input_json_delta(index, args)).await {
                    return false;
                }
            }
            send_event(tx, &event_content_block_stop(index)).await
        }
        None => true,
    }
}

#[allow(clippy::too_many_arguments)]
async fn emit_anthropic_envelope(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    events: Vec<EnvelopeStreamEvent>,
    id: &str,
    model: &str,
    input_tokens: u32,
    message_started: &mut bool,
    next_block_index: &mut i64,
    open_block: &mut Option<AnthropicOpenBlock>,
    recorded_text: &mut String,
    tool_names: &mut Vec<String>,
) -> bool {
    for event in events {
        match event {
            EnvelopeStreamEvent::TextDelta(text) => {
                if matches!(open_block, Some(AnthropicOpenBlock::Tool { .. }))
                    && !close_anthropic_block(tx, open_block).await
                {
                    return false;
                }
                if !ensure_anthropic_message_start(tx, id, model, input_tokens, message_started)
                    .await
                {
                    return false;
                }
                if open_block.is_none() {
                    let index = *next_block_index;
                    *next_block_index += 1;
                    if !send_event(tx, &event_text_start(index)).await {
                        return false;
                    }
                    *open_block = Some(AnthropicOpenBlock::Text { index });
                }
                if let Some(AnthropicOpenBlock::Text { index }) = open_block
                    && !send_event(tx, &event_text_delta(*index, text.clone())).await
                {
                    return false;
                }
                recorded_text.push_str(&text);
            }
            EnvelopeStreamEvent::ToolStart { name, .. } => {
                if !close_anthropic_block(tx, open_block).await {
                    return false;
                }
                if !ensure_anthropic_message_start(tx, id, model, input_tokens, message_started)
                    .await
                {
                    return false;
                }
                let index = *next_block_index;
                *next_block_index += 1;
                let tool_id = format!("toolu_{}", bicycle_protocol::session::new_request_id());
                if !send_event(tx, &event_tool_use_start(index, &tool_id, &name)).await {
                    return false;
                }
                tool_names.push(name);
                *open_block = Some(AnthropicOpenBlock::Tool {
                    index,
                    args: String::new(),
                });
            }
            EnvelopeStreamEvent::ToolArgsDelta { delta, .. } => {
                if let Some(AnthropicOpenBlock::Tool { index, args }) = open_block {
                    args.push_str(&delta);
                    if !send_event(tx, &event_input_json_delta(*index, delta)).await {
                        return false;
                    }
                }
            }
            EnvelopeStreamEvent::ToolEnd { .. } => {
                if !close_anthropic_block(tx, open_block).await {
                    return false;
                }
            }
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
async fn finish_anthropic_tool_stream(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    id: &str,
    model: &str,
    input_tokens: u32,
    message_started: &mut bool,
    next_block_index: &mut i64,
    open_block: &mut Option<AnthropicOpenBlock>,
    mut stop_reason: StopReason,
    stop_sequence: Option<String>,
    usage: Usage,
    recorder: &mut TurnRecorder,
    recorded_text: &str,
    tool_names: &[String],
) {
    ensure_anthropic_message_start(tx, id, model, input_tokens, message_started).await;
    if open_block.is_none() && tool_names.is_empty() && *next_block_index == 0 {
        let _ = send_event(tx, &event_text_start(0)).await;
        *next_block_index = 1;
    }
    close_anthropic_block(tx, open_block).await;
    if !tool_names.is_empty() {
        stop_reason = StopReason::ToolUse;
    }
    let record_text = if tool_names.is_empty() {
        recorded_text.to_owned()
    } else {
        format!("[{} tool call(s)]", tool_names.len())
    };
    recorder
        .finish(
            &record_text,
            MessageStatus::Complete,
            finish_name(&stop_reason),
            Some(openai_usage(&usage)),
            None,
        )
        .await;
    let output_tokens = usage.output_tokens;
    let _ = send_event(
        tx,
        &event_message_delta(stop_reason, stop_sequence, output_tokens),
    )
    .await;
    let _ = send_event(tx, &event_message_stop()).await;
}

#[allow(clippy::too_many_arguments)]
async fn fail_anthropic_tool_stream(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    message_started: &bool,
    open_block: &mut Option<AnthropicOpenBlock>,
    recorder: &mut TurnRecorder,
    recorded_text: &str,
    status_label: &str,
    message: &str,
) {
    if *message_started {
        close_anthropic_block(tx, open_block).await;
    }
    recorder
        .finish(
            recorded_text,
            MessageStatus::Error,
            status_label,
            None,
            Some(message),
        )
        .await;
    let _ = send_named(tx, "error", &error_event_value("api_error", message)).await;
}

/// Send one named SSE event; false when the client is gone.
async fn send_event(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    event: &MessageStreamEvent,
) -> bool {
    send_named(tx, event.kind(), event).await
}

async fn send_named<T: serde::Serialize + ?Sized>(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    name: &str,
    payload: &T,
) -> bool {
    let data = serde_json::to_string(payload).expect("Anthropic events serialize");
    tx.send(Ok(Event::default().event(name).data(data)))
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
        let _ = send_event(tx, &event_text_start(0)).await;
    }
    emitted.push_str(&tail);
    let _ = send_event(tx, &event_text_delta(0, tail)).await;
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
        let _ = send_event(tx, &event_content_block_stop(0)).await;
    }
    let finish = finish_name(&stop_reason);
    let record_usage = openai_usage(&usage);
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
        &event_message_delta(stop_reason, stop_sequence, usage.output_tokens),
    )
    .await;
    let _ = send_event(tx, &event_message_stop()).await;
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
        let _ = send_event(tx, &event_content_block_stop(0)).await;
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
    let _ = send_named(tx, "error", &error_event_value("api_error", message)).await;
}

fn finish_name(reason: &StopReason) -> &str {
    reason.as_str()
}

/// The recorder persists the shared OpenAI usage shape.
fn openai_usage(usage: &Usage) -> bicycle_protocol::openai::Usage {
    bicycle_protocol::openai::usage(usage.input_tokens as u32, usage.output_tokens as u32)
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
    (status, Json(error_response(kind, message))).into_response()
}

/// `POST /v1/messages/count_tokens`: relay to an Anthropic upstream when the
/// model is served there; otherwise return a local heuristic estimate.
pub async fn count_tokens(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    AnthropicJson(req): AnthropicJson<MessageCountTokensParams>,
) -> Response {
    let anthropic_hints = upstream::AnthropicHeaderHints::from_headers(&headers);
    let model_name = req.model.as_str();
    let mut target_name = model_name.to_owned();
    if model_name == routing::AUTO_MODEL
        && let Some(last_user) = req
            .messages
            .iter()
            .rev()
            .find(|m| message_role(m) == "user")
        && let Ok(Some(decision)) =
            routing::resolve(&state.inference(), &message_text(last_user), model_name).await
    {
        target_name = decision.model;
    }

    if let Some(provider) = upstream::match_upstream(&state.config.upstreams, &target_name)
        && (state.repo.get(&target_name).is_none() || provider.prefer)
        && provider.kind == UpstreamKind::Anthropic
    {
        let upstream_model = provider.upstream_model(&target_name);
        let body = serde_json::to_value(&req).unwrap_or_else(|_| serde_json::json!({}));
        return upstream::count_tokens(provider, body, &upstream_model, Some(&anthropic_hints))
            .await;
    }
    if state.repo.get(&target_name).is_none()
        && upstream::match_upstream(&state.config.upstreams, &target_name).is_none()
    {
        return api_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("model: {target_name}"),
        );
    }

    Json(serde_json::json!({ "input_tokens": estimate_count_tokens(&req) })).into_response()
}

/// Heuristic input-token count (CJK ≈ 1 token/char, ASCII ≈ 4 chars/token) plus
/// per-message framing overhead.
fn estimate_count_tokens(req: &MessageCountTokensParams) -> i64 {
    let system_text = match serde_json::to_value(&req.system) {
        Ok(Value::String(text)) => text,
        Ok(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    let mut tokens = bicycle_llm::context::estimate_tokens(&system_text) as i64;
    for message in &req.messages {
        tokens += bicycle_llm::context::estimate_tokens(&worker_message_text(message)) as i64 + 4;
    }
    if let Ok(value) = serde_json::to_value(&req.tools)
        && !value.is_null()
    {
        tokens += bicycle_llm::context::estimate_tokens(&value.to_string()) as i64;
    }
    tokens.max(1)
}
