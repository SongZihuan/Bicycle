//! `POST /v1/chat/completions` (OpenAI-compatible, SSE and tool envelopes).

use crate::inference::chat::PumpEvent;
use crate::inference::tool_stream::{EnvelopeStreamEvent, ToolEnvelopeStream};
use crate::inference::tools::{ToolChoice, ToolReply};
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
        self, ChatChoice, ChatCompletionChunk, ChatCompletionMessageToolCalls,
        ChatCompletionRequestMessage, CreateChatCompletionRequest, ErrorResponse,
        FinishReason as OpenAiFinish, Role, SSE_DONE, Stop, finish_reason_name,
    },
    v1::{ChatMessage, GenerateRequest, SamplingParams},
};
use tokio::sync::{OwnedMutexGuard, mpsc};
use tokio_stream::wrappers::ReceiverStream;

use crate::{
    api::{
        OpenAiJson,
        errors::{aggregate_error_response, chat_error_response, openai_error, worker_error_body},
        sse::{StopBuffer, sse_json},
    },
    config::ApiConfig,
    control::nodes::worker_link::Generation,
    conversations::store::{MessageStatus, StoredMessage},
    inference::chat::{self, TurnRecorder},
    inference::{grammar, routing, tools, upstream},
    state::AppState,
};

/// OpenAI-compatible chat completions backed by a connected worker.
pub async fn chat_completions(
    State(state): State<AppState>,
    OpenAiJson(mut req): OpenAiJson<CreateChatCompletionRequest>,
) -> Response {
    // `"model": "auto"` is resolved before validation: a policy may point the
    // request at any installed model.
    let mut preferred_device = None;
    if req.model == routing::AUTO_MODEL {
        let text = req
            .messages
            .iter()
            .rev()
            .find(|message| openai::message_role(message) == Role::User)
            .map(openai::message_text)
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
    let fallback = match upstream::resolve_target(&state.config.upstreams, &state.repo, &req.model)
    {
        upstream::ModelTarget::Upstream(provider) => {
            let upstream_model = provider.upstream_model(&req.model);
            return upstream::chat_completions(
                provider,
                &req,
                &upstream_model,
                state.config.api.default_max_tokens,
            )
            .await;
        }
        upstream::ModelTarget::Unknown => {
            return openai_error(
                StatusCode::NOT_FOUND,
                "invalid_request_error",
                format!("The model `{}` does not exist.", req.model),
                Some("model"),
                Some("model_not_found"),
            );
        }
        upstream::ModelTarget::Local { fallback } => fallback,
    };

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
    let tools_value = req
        .tools
        .as_ref()
        .and_then(|tools| serde_json::to_value(tools).ok());
    let tool_specs = match tools::parse_tools(tools_value.as_ref()) {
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
    let tool_choice_value = req
        .tool_choice
        .as_ref()
        .and_then(|choice| serde_json::to_value(choice).ok());
    let tool_choice = match tools::parse_tool_choice(tool_choice_value.as_ref(), &tool_specs) {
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
    let allow_parallel = req.parallel_tool_calls.unwrap_or(true);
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
        Some(grammar::router_tool_grammar(
            &tool_specs,
            &tool_choice,
            allow_parallel,
        ))
    } else {
        response_grammar
    };

    // `prompt_cache_key` (then `user`) pins a persisted session; unkeyed
    // requests are stateless (no shared lock, no session rows).
    let affinity = req.prompt_cache_key.clone().or_else(|| user_field(&req));
    let explicit_session = affinity.is_some();
    let ttft = Duration::from_secs(state.config.api.ttft_timeout_secs);
    let token_timeout = Duration::from_secs(state.config.api.token_timeout_secs);
    let session_id = affinity
        .clone()
        .unwrap_or_else(|| format!("http-{}", bicycle_protocol::session::new_request_id()));
    let session_guard = match affinity.as_deref() {
        Some(key) => match state.runtimes.lock_timeout(key, ttft + token_timeout).await {
            Some(guard) => Some(guard),
            None => {
                return openai_error(
                    StatusCode::CONFLICT,
                    "invalid_request_error",
                    "Another request is already running for this session.",
                    None,
                    Some("session_busy"),
                );
            }
        },
        None => None,
    };

    let streaming = openai::chat_is_streaming(&req);
    let include_usage = openai::chat_include_usage(&req);
    let stop = req.stop.clone();
    let model = req.model.clone();

    // Replay stored history when the client sends only the new user message.
    let mut worker_request = to_worker_request(&req, &session_id, &state.config.api, grammar);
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
        // The tool protocol is prepended after fitting; reserve room so it is
        // never the part that gets truncated.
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
        .find(|m| openai::message_role(m) == Role::User)
        .map(openai::message_text);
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
                // Drop without recording: the upstream serves the turn instead.
                drop(recorder);
                let upstream_model = provider.upstream_model(&req.model);
                return upstream::chat_completions(
                    provider,
                    &req,
                    &upstream_model,
                    state.config.api.default_max_tokens,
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

    let id = format!("chatcmpl-{}", generation.request_id);
    let created = bicycle_protocol::time::now_unix();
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
                    match tools::parse_tool_reply(&completion.text, allow_parallel) {
                        Some(ToolReply::Final(content)) => completion.text = content,
                        Some(ToolReply::Tools(calls)) => {
                            tool_calls = Some(
                                calls
                                    .iter()
                                    .map(|c| tools::tool_call(&c.name, &c.arguments))
                                    .collect(),
                            );
                            completion.finish = OpenAiFinish::ToolCalls;
                        }
                        // Grammar-constrained output should always parse;
                        // an unconstrained worker reply is passed through.
                        None => {}
                    }
                }
                let mut response = openai::chat_completion_response(&id, &model, created);
                response.choices.push(ChatChoice {
                    index: 0,
                    message: openai::assistant_message(
                        (tool_calls.is_none()).then_some(completion.text),
                        tool_calls,
                    ),
                    finish_reason: Some(completion.finish),
                    logprobs: None,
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
    req: &CreateChatCompletionRequest,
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
                role: match openai::message_role(m) {
                    Role::Tool => "user".to_owned(),
                    role => openai::role_name(role).to_owned(),
                },
                content: worker_message_text(m),
            })
            .collect(),
        sampling: Some(SamplingParams {
            temperature: req.temperature.unwrap_or(api.sampling.temperature),
            top_p: req.top_p.unwrap_or(api.sampling.top_p),
            top_k: api.sampling.top_k,
            repeat_penalty: api.sampling.repeat_penalty,
            seed: openai::chat_seed(req).map_or(0, |seed| seed as u64),
            max_tokens: openai::chat_max_output_tokens(req).unwrap_or(api.default_max_tokens),
        }),
        grammar_gbnf: grammar.unwrap_or_default(),
        chat_template_override: String::new(),
    }
}

/// Text of one request message, keeping tool results and prior calls visible
/// to the model in a plain-chat form.
fn worker_message_text(message: &ChatCompletionRequestMessage) -> String {
    let mut text = openai::message_text(message);
    if openai::message_role(message) == Role::Tool {
        return format!("【工具结果】\n{text}");
    }
    if let ChatCompletionRequestMessage::Assistant(assistant) = message
        && let Some(calls) = &assistant.tool_calls
    {
        for call in calls {
            if let ChatCompletionMessageToolCalls::Function(call) = call {
                text.push_str(&format!(
                    "\n{{\"action\":\"tool\",\"name\":\"{}\",\"arguments\":{}}}",
                    call.function.name, call.function.arguments
                ));
            }
        }
    }
    text
}

/// Worker grammar implied by the OpenAI `response_format` field.
fn response_format_grammar(
    format: Option<&bicycle_protocol::openai::ResponseFormat>,
) -> Result<Option<String>, grammar::GrammarError> {
    match format {
        None | Some(bicycle_protocol::openai::ResponseFormat::Text) => Ok(None),
        Some(bicycle_protocol::openai::ResponseFormat::JsonObject) => {
            Ok(Some(grammar::json_value_grammar()))
        }
        Some(bicycle_protocol::openai::ResponseFormat::JsonSchema { json_schema }) => {
            grammar::json_schema_grammar(&json_schema.schema).map(Some)
        }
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
                    finish_reason_name(completion.finish),
                    completion.usage.clone(),
                    None,
                )
                .await;
            Ok(completion)
        }
        Err(err) => {
            recorder.record_aggregate_error(&err).await;
            Err(aggregate_error_response(&err))
        }
    }
}

/// Real-time SSE for tool-enabled turns: `ToolEnvelopeStream` incrementally
/// decodes the envelope so text deltas and per-index `tool_calls` argument
/// fragments reach the client as tokens arrive (no aggregate-then-replay).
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
    session_guard: Option<OwnedMutexGuard<()>>,
) -> Response {
    let created = bicycle_protocol::time::now_unix();
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(32);

    tokio::spawn(async move {
        let _session_guard = session_guard;
        let mut generation = generation;
        let mut buffer = StopBuffer::new(stop.as_ref());
        let mut parser = ToolEnvelopeStream::new();
        let mut timeout = ttft;
        let mut recorded_text = String::new();
        let mut tool_names: std::collections::HashMap<u32, String> =
            std::collections::HashMap::new();
        let mut tool_ids: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
        let mut args_sent: std::collections::HashSet<u32> = std::collections::HashSet::new();

        let _ = tx
            .send(Ok(sse_json(&role_chunk(
                &id,
                &model,
                created,
                include_usage,
            ))))
            .await;

        async fn fill_missing_args(
            tx: &mpsc::Sender<Result<Event, Infallible>>,
            id: &str,
            model: &str,
            created: u64,
            tool_names: &std::collections::HashMap<u32, String>,
            args_sent: &std::collections::HashSet<u32>,
        ) {
            let mut indices: Vec<u32> = tool_names.keys().copied().collect();
            indices.sort_unstable();
            for index in indices {
                if !args_sent.contains(&index) {
                    let _ = tx
                        .send(Ok(sse_json(&tool_delta_chunk(
                            id,
                            model,
                            created,
                            index,
                            None,
                            Some("{}".into()),
                        ))))
                        .await;
                }
            }
        }

        'stream: loop {
            match chat::next_event(&mut generation, timeout).await {
                PumpEvent::Started { .. } => timeout = token_timeout,
                PumpEvent::Token(token) => {
                    timeout = token_timeout;
                    let (text, stopped) = buffer.push(&token);
                    let mut parsed = parser.push(&text);
                    if stopped {
                        let tail = buffer.flush();
                        parsed.extend(parser.push(&tail));
                        parsed.extend(parser.finish());
                    }
                    if !send_chat_envelope_events(
                        parsed,
                        &tx,
                        &id,
                        &model,
                        created,
                        &mut recorded_text,
                        &mut tool_names,
                        &mut tool_ids,
                        &mut args_sent,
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
                        fill_missing_args(&tx, &id, &model, created, &tool_names, &args_sent).await;
                        close_chat_tool_stream(
                            &tx,
                            &id,
                            &model,
                            created,
                            OpenAiFinish::Stop,
                            bicycle_protocol::openai::usage(0, 0),
                            &recorded_text,
                            &tool_names,
                            &mut recorder,
                            include_usage,
                        )
                        .await;
                        return;
                    }
                }
                PumpEvent::Finished { usage, finish } => {
                    let tail = buffer.flush();
                    let mut parsed = parser.push(&tail);
                    parsed.extend(parser.finish());
                    let _ = send_chat_envelope_events(
                        parsed,
                        &tx,
                        &id,
                        &model,
                        created,
                        &mut recorded_text,
                        &mut tool_names,
                        &mut tool_ids,
                        &mut args_sent,
                    )
                    .await;
                    fill_missing_args(&tx, &id, &model, created, &tool_names, &args_sent).await;
                    close_chat_tool_stream(
                        &tx,
                        &id,
                        &model,
                        created,
                        finish,
                        usage,
                        &recorded_text,
                        &tool_names,
                        &mut recorder,
                        include_usage,
                    )
                    .await;
                    break 'stream;
                }
                PumpEvent::Failed { code, message } => {
                    recorder
                        .finish(
                            &recorded_text,
                            MessageStatus::Error,
                            "error",
                            None,
                            Some(&message),
                        )
                        .await;
                    let _ = tx
                        .send(Ok(sse_json(&worker_error_body(code, message))))
                        .await;
                    break 'stream;
                }
                PumpEvent::Timeout => {
                    recorder
                        .finish(
                            &recorded_text,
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
                    break 'stream;
                }
                PumpEvent::Disconnected => {
                    recorder
                        .finish(
                            &recorded_text,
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
                    break 'stream;
                }
            }
        }

        let _ = tx.send(Ok(Event::default().data(SSE_DONE))).await;
    });

    Sse::new(ReceiverStream::new(rx))
        .keep_alive(KeepAlive::default())
        .into_response()
}

#[allow(clippy::too_many_arguments)]
async fn send_chat_envelope_events(
    events: Vec<EnvelopeStreamEvent>,
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    id: &str,
    model: &str,
    created: u64,
    recorded_text: &mut String,
    tool_names: &mut std::collections::HashMap<u32, String>,
    tool_ids: &mut std::collections::HashMap<u32, String>,
    args_sent: &mut std::collections::HashSet<u32>,
) -> bool {
    let mut out = Vec::with_capacity(events.len());
    for event in events {
        match event {
            EnvelopeStreamEvent::TextDelta(text) => {
                recorded_text.push_str(&text);
                out.push(Ok(sse_json(&openai::content_chunk(
                    id, model, created, text,
                ))));
            }
            EnvelopeStreamEvent::ToolStart { index, name } => {
                let call_id = format!(
                    "call_{}_{}",
                    bicycle_protocol::session::new_request_id(),
                    index
                );
                tool_names.insert(index, name.clone());
                tool_ids.insert(index, call_id.clone());
                out.push(Ok(sse_json(&tool_delta_chunk(
                    id,
                    model,
                    created,
                    index,
                    Some((&call_id, &name)),
                    None,
                ))));
            }
            EnvelopeStreamEvent::ToolArgsDelta { index, delta } => {
                args_sent.insert(index);
                out.push(Ok(sse_json(&tool_delta_chunk(
                    id,
                    model,
                    created,
                    index,
                    None,
                    Some(delta),
                ))));
            }
            EnvelopeStreamEvent::ToolEnd { .. } => {}
        }
    }
    for event in out {
        if tx.send(event).await.is_err() {
            return false;
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
async fn close_chat_tool_stream(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    id: &str,
    model: &str,
    created: u64,
    finish: OpenAiFinish,
    usage: bicycle_protocol::openai::Usage,
    recorded_text: &str,
    tool_names: &std::collections::HashMap<u32, String>,
    recorder: &mut TurnRecorder,
    include_usage: bool,
) {
    let finish = if tool_names.is_empty() {
        finish
    } else {
        OpenAiFinish::ToolCalls
    };
    recorder
        .finish(
            recorded_text,
            MessageStatus::Complete,
            finish_reason_name(finish),
            Some(usage.clone()),
            None,
        )
        .await;
    let _ = tx
        .send(Ok(sse_json(&openai::finish_chunk(
            id, model, created, finish,
        ))))
        .await;
    if include_usage {
        let _ = tx
            .send(Ok(sse_json(&openai::usage_chunk(
                id, model, created, usage,
            ))))
            .await;
    }
}

/// Build one `tool_calls` delta chunk with an explicit `index` (unlike
/// `openai::tool_calls_chunk`, which always numbers from 0).
pub(crate) fn tool_delta_chunk(
    id: &str,
    model: &str,
    created: u64,
    index: u32,
    start: Option<(&str, &str)>,
    arguments: Option<String>,
) -> openai::ChatCompletionChunk {
    let mut chunk = openai::chat_chunk(id, model, created);
    chunk.choices.push(openai::ChunkChoice {
        index: 0,
        delta: openai::Delta {
            tool_calls: Some(vec![openai::ChatCompletionMessageToolCallChunk {
                index,
                id: start.map(|(id, _)| id.to_owned()),
                r#type: start.map(|_| openai::FunctionType::Function),
                function: Some(openai::FunctionCallStream {
                    name: start.map(|(_, name)| name.to_owned()),
                    arguments,
                }),
            }]),
            ..Default::default()
        },
        finish_reason: None,
        logprobs: None,
    });
    chunk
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
    session_guard: Option<OwnedMutexGuard<()>>,
) -> Response {
    let created = bicycle_protocol::time::now_unix();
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
                            .send(Ok(sse_json(&openai::content_chunk(
                                &id, &model, created, text,
                            ))))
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
                            .send(Ok(sse_json(&openai::finish_chunk(
                                &id,
                                &model,
                                created,
                                OpenAiFinish::Stop,
                            ))))
                            .await;
                        break;
                    }
                }
                PumpEvent::Finished { usage, finish } => {
                    emit_tail(&mut buffer, &mut emitted, &tx, &id, &model, created).await;
                    recorder
                        .finish(
                            &emitted,
                            MessageStatus::Complete,
                            finish_reason_name(finish),
                            Some(usage.clone()),
                            None,
                        )
                        .await;
                    // OpenAI order: the finish-reason chunk comes first, then
                    // the usage-only chunk right before `[DONE]`.
                    let _ = tx
                        .send(Ok(sse_json(&openai::finish_chunk(
                            &id, &model, created, finish,
                        ))))
                        .await;
                    if include_usage {
                        let _ = tx
                            .send(Ok(sse_json(&openai::usage_chunk(
                                &id, &model, created, usage,
                            ))))
                            .await;
                    }
                    break;
                }
                PumpEvent::Failed { code, message } => {
                    emit_tail(&mut buffer, &mut emitted, &tx, &id, &model, created).await;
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
                    emit_tail(&mut buffer, &mut emitted, &tx, &id, &model, created).await;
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
                    emit_tail(&mut buffer, &mut emitted, &tx, &id, &model, created).await;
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
) {
    let tail = buffer.flush();
    if tail.is_empty() {
        return;
    }
    emitted.push_str(&tail);
    let _ = tx
        .send(Ok(sse_json(&openai::content_chunk(
            id, model, created, tail,
        ))))
        .await;
}

fn role_chunk(id: &str, model: &str, created: u64, _include_usage: bool) -> ChatCompletionChunk {
    openai::role_chunk(id, model, created)
}

#[allow(deprecated)]
fn user_field(req: &openai::CreateChatCompletionRequest) -> Option<String> {
    req.user.clone()
}
