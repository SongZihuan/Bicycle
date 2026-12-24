//! OpenAI-compatible Responses API (`POST /v1/responses`).
//!
//! Supports text and function-tool turns (`function_call` / `function_call_output`
//! input items, flat `tools` specs, `tool_choice`, and `text.format` JSON
//! grammars) plus upstream relay, parallel tool calls and real-time tool-call
//! streaming. Non-function tools (file search, web search) and reasoning input
//! are not supported. Everything local runs through the same chat pipeline
//! ([`crate::inference::chat`]). Responses with `store` enabled (default, always
//! on for `background: true`) are persisted locally and can be retrieved,
//! streamed via `GET /responses/{id}?stream=true`, cancelled (background) and
//! chained via `previous_response_id`.

use std::{convert::Infallible, sync::Arc, time::Duration};

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::sse::KeepAlive,
    response::{IntoResponse, Response as HttpResponse, sse::Event, sse::Sse},
};
use axum_extra::extract::Query;
use bicycle_protocol::{
    openai::{
        FinishReason as OpenAiFinish, Stop, finish_reason_name, stop_find, usage as openai_usage,
    },
    responses::{
        self, CreateResponse, IncompleteDetails, Instructions, OutputStatus, Response,
        ResponseError, ResponseErrorCode, ResponseStatus, ResponseStreamEvent, SSE_DONE,
        TextResponseFormatConfiguration,
    },
    v1::{ChatMessage, GenerateRequest, SamplingParams},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{OwnedMutexGuard, mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;

use crate::{
    api::{
        OpenAiJson,
        errors::{chat_error_response, openai_error, worker_error},
        sse::StopBuffer,
    },
    config::ApiConfig,
    config::UpstreamKind,
    control::nodes::worker_link::Generation,
    conversations::store::{MessageStatus, SessionStore, StoredResponse},
    inference::chat::{self, PumpEvent, TurnRecorder},
    inference::tool_stream::{EnvelopeStreamEvent, ToolEnvelopeStream},
    inference::tools::ToolReply,
    inference::{grammar, routing, tools, upstream},
    state::AppState,
};
/// `POST /v1/responses`: OpenAI Responses API, non-streaming or SSE.
pub async fn responses(
    State(state): State<AppState>,
    OpenAiJson(mut req): OpenAiJson<CreateResponse>,
) -> HttpResponse {
    // `"model": "auto"` resolves through `[routing]` before target selection.
    let mut preferred_device = None;
    if req.model.as_deref().unwrap_or("") == routing::AUTO_MODEL {
        let text = tools::responses_input_messages(&req.input)
            .ok()
            .and_then(|messages| {
                messages
                    .into_iter()
                    .rev()
                    .find(|m| m.role == "user")
                    .map(|m| m.content)
            })
            .unwrap_or_default();
        match routing::resolve(
            &state.inference(),
            &text,
            req.model.as_deref().unwrap_or(""),
        )
        .await
        {
            Ok(Some(decision)) => {
                tracing::info!(
                    target: "bicycle::routing",
                    intent = %decision.intent,
                    model = %decision.model,
                    classifier = decision.classifier,
                    "routed request"
                );
                req.model = Some(decision.model);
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
    let model = req.model.as_deref().unwrap_or("").to_owned();
    let fallback = match upstream::resolve_target(&state.config.upstreams, &state.repo, &model) {
        upstream::ModelTarget::Upstream(provider) => {
            let upstream_model = provider.upstream_model(&model);
            return upstream::responses(
                provider,
                &req,
                &upstream_model,
                &model,
                state.config.api.default_max_tokens,
                Some(&state.sessions),
            )
            .await;
        }
        upstream::ModelTarget::Unknown => {
            return openai_error(
                StatusCode::NOT_FOUND,
                "invalid_request_error",
                format!("The model `{model}` does not exist."),
                Some("model"),
                Some("model_not_found"),
            );
        }
        upstream::ModelTarget::Local { fallback } => fallback,
    };
    let input = &req.input;
    let input_chat = match tools::responses_input_messages(input) {
        Ok(messages) => messages,
        Err(message) => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                message,
                Some("input"),
                Some("unsupported_parameter"),
            );
        }
    };
    let tools_value = req
        .tools
        .as_ref()
        .and_then(|tools| serde_json::to_value(tools).ok());
    let tool_specs = match tools::responses_tool_specs(tools_value.as_ref()) {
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
    let choice_value = req
        .tool_choice
        .as_ref()
        .and_then(|choice| serde_json::to_value(choice).ok())
        .and_then(|value| tools::normalize_responses_tool_choice(Some(&value)));
    let tool_choice = match tools::parse_tool_choice(choice_value.as_ref(), &tool_specs) {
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
    if tool_specs.is_empty()
        && matches!(
            tool_choice,
            tools::ToolChoice::Required | tools::ToolChoice::Function(_)
        )
    {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "`tool_choice` requires at least one tool.",
            Some("tool_choice"),
            Some("invalid_parameter"),
        );
    }
    let tools_enabled = !tool_specs.is_empty() && tool_choice != tools::ToolChoice::None;
    let allow_parallel = req.parallel_tool_calls.unwrap_or(true);
    let response_grammar = match responses_format_grammar(&req) {
        Ok(grammar) => grammar,
        Err(err) => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                err,
                Some("text.format"),
                Some("invalid_parameter"),
            );
        }
    };
    if tools_enabled && response_grammar.is_some() {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "`text.format` JSON output cannot be combined with `tools`.",
            Some("text.format"),
            Some("invalid_parameter"),
        );
    }
    let worker_grammar = if tools_enabled {
        Some(grammar::router_tool_grammar(
            &tool_specs,
            &tool_choice,
            allow_parallel,
        ))
    } else {
        response_grammar
    };

    // `prompt_cache_key` / `previous_response_id` pin a persisted session.
    let affinity = req
        .prompt_cache_key
        .clone()
        .or_else(|| req.previous_response_id.clone());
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

    let streaming = req.stream.unwrap_or(false);
    let stop = None;

    let mut worker_request =
        to_worker_request(&req, &model, &session_id, &state.config.api, worker_grammar);
    // `previous_response_id` chains context from a locally stored response.
    let prior_context: Vec<ChatMessage> = match req.previous_response_id.as_deref() {
        Some(prev_id) => match state.sessions.get_stored_response(prev_id).await {
            Ok(Some(record)) => {
                serde_json::from_value::<Vec<(String, String)>>(record.context_messages)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(role, content)| ChatMessage { role, content })
                    .collect()
            }
            Ok(None) => Vec::new(),
            Err(err) => {
                tracing::warn!(%err, "cannot load previous response context");
                Vec::new()
            }
        },
        None => Vec::new(),
    };
    if !prior_context.is_empty() {
        let insert_at = worker_request
            .messages
            .iter()
            .take_while(|m| m.role == "system")
            .count();
        worker_request
            .messages
            .splice(insert_at..insert_at, prior_context);
    } else if explicit_session && input_chat.len() == 1 {
        match state
            .sessions
            .history(&session_id, chat::MAX_HISTORY_MESSAGES)
            .await
        {
            Ok(recent) => {
                let current = std::mem::take(&mut worker_request.messages);
                worker_request.messages = merge_history(recent, current);
            }
            Err(err) => tracing::warn!(%err, "cannot load session history"),
        }
    }

    let max_tokens = req
        .max_output_tokens
        .unwrap_or(state.config.api.default_max_tokens);
    let mut history_budget = chat::history_budget(state.config.worker.default_ctx, max_tokens);
    if tools_enabled {
        history_budget = history_budget.saturating_sub(1024).max(256);
    }
    worker_request.messages =
        chat::fit_messages(std::mem::take(&mut worker_request.messages), history_budget);
    let cache = LocalCache {
        store: state.sessions.clone(),
        id: String::new(),
        model: model.clone(),
        input_items: input_items_value(&input_chat),
        // Context snapshot excludes tool-envelope prompt injection; id set after dispatch.
        context: worker_request.messages.clone(),
        enabled: req.store.unwrap_or(true) || req.background == Some(true),
    };
    if tools_enabled {
        tools::prepend_protocol(&mut worker_request.messages, &tool_specs, allow_parallel);
    }

    let recorder_user_text = // The newest user message is the one this turn adds.
        input_chat
            .iter()
            .rev()
            .find(|m| m.role == "user")
            .map(|m| m.content.clone());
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
                return upstream::responses(
                    provider,
                    &req,
                    &upstream_model,
                    &model,
                    state.config.api.default_max_tokens,
                    Some(&state.sessions),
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

    let id = format!("resp_{}", generation.request_id);
    let cache = LocalCache {
        id: id.clone(),
        ..cache
    };
    if req.background == Some(true) {
        let mut initial = responses::new_response(
            &id,
            &model,
            bicycle_protocol::time::now_unix(),
            ResponseStatus::InProgress,
        );
        initial.background = Some(true);
        initial.instructions = req.instructions.clone().map(Instructions::Text);
        initial.max_output_tokens = req.max_output_tokens;
        initial.temperature = req.temperature;
        initial.top_p = req.top_p;
        cache.save(&initial).await;

        let (done_tx, _) = watch::channel(false);
        let task_done = done_tx.clone();
        let task_id = id.clone();
        let task_model = model.clone();
        let task_instructions = req.instructions.clone();
        let task_max_out = req.max_output_tokens;
        let task_temp = req.temperature;
        let task_top_p = req.top_p;
        let handle = tokio::spawn(async move {
            let _session_guard = session_guard;
            let mut generation = generation;
            let mut recorder = recorder;
            let mut text = String::new();
            let mut timeout = ttft;
            let outcome = loop {
                match chat::next_event(&mut generation, timeout).await {
                    PumpEvent::Started { .. } => timeout = token_timeout,
                    PumpEvent::Token(token) => {
                        timeout = token_timeout;
                        text.push_str(&token);
                    }
                    PumpEvent::Finished { usage, finish } => {
                        break Ok((usage, finish));
                    }
                    PumpEvent::Failed { message, .. } => break Err(message),
                    PumpEvent::Timeout => break Err("worker_timeout".to_owned()),
                    PumpEvent::Disconnected => {
                        break Err("worker_disconnected".to_owned());
                    }
                }
            };
            match outcome {
                Ok((usage, finish)) => {
                    let mut finish = finish;
                    if let Some(stop) = &stop
                        && let Some(index) = bicycle_protocol::openai::stop_find(stop, &text)
                    {
                        text.truncate(index);
                        finish = OpenAiFinish::Stop;
                    }
                    let completion = Completion {
                        request_id: task_id.trim_start_matches("resp_").to_owned(),
                        text,
                        usage: usage.clone(),
                    };
                    recorder
                        .finish(
                            &completion.text,
                            MessageStatus::Complete,
                            finish_reason_name(finish),
                            Some(usage.clone()),
                            None,
                        )
                        .await;
                    let mut response = build_local_completed_response(
                        &task_id,
                        &task_model,
                        &completion,
                        &req,
                        tools_enabled,
                        allow_parallel,
                    );
                    response.background = Some(true);
                    response.instructions = task_instructions.map(Instructions::Text);
                    response.max_output_tokens = task_max_out;
                    response.temperature = task_temp;
                    response.top_p = task_top_p;
                    if finish == OpenAiFinish::Length {
                        response.status = ResponseStatus::Incomplete;
                        response.incomplete_details = Some(IncompleteDetails {
                            reason: "max_output_tokens".into(),
                        });
                    }
                    cache.save(&response).await;
                }
                Err(message) => {
                    recorder
                        .finish(&text, MessageStatus::Error, "error", None, Some(&message))
                        .await;
                    let mut response = responses::new_response(
                        &task_id,
                        &task_model,
                        bicycle_protocol::time::now_unix(),
                        ResponseStatus::Failed,
                    );
                    response.background = Some(true);
                    response.error = Some(ResponseError {
                        code: ResponseErrorCode::ServerError,
                        message,
                        misalignment: None,
                        param: None,
                        r#type: Some("server_error".into()),
                    });
                    cache.save(&response).await;
                }
            }
            background_tasks()
                .lock()
                .expect("background tasks lock")
                .remove(&task_id);
            task_done.send_replace(true);
        });
        background_tasks()
            .lock()
            .expect("background tasks lock")
            .insert(
                id.clone(),
                BackgroundTask {
                    abort: handle.abort_handle(),
                    done: done_tx,
                },
            );

        if streaming {
            return stored_response_sse(state.sessions.clone(), id, Some(initial)).await;
        }
        return Json(initial).into_response();
    }

    if streaming {
        if tools_enabled {
            stream_tool_response(
                generation,
                id,
                model,
                stop,
                req.instructions.clone(),
                recorder,
                ttft,
                token_timeout,
                session_guard,
                cache,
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
                cache,
            )
        }
    } else {
        match collect(generation, stop, ttft, token_timeout, &mut recorder).await {
            Ok(completion) => {
                let response = build_local_completed_response(
                    &id,
                    &model,
                    &completion,
                    &req,
                    tools_enabled,
                    allow_parallel,
                );
                cache.save(&response).await;
                Json(response).into_response()
            }
            Err(response) => response,
        }
    }
}

fn build_local_completed_response(
    id: &str,
    model: &str,
    completion: &Completion,
    req: &CreateResponse,
    tools_enabled: bool,
    allow_parallel: bool,
) -> Response {
    let mut response = responses::new_response(
        id.to_owned(),
        model.to_owned(),
        bicycle_protocol::time::now_unix(),
        ResponseStatus::Completed,
    );
    response.instructions = req.instructions.clone().map(Instructions::Text);
    response.max_output_tokens = req.max_output_tokens;
    response.temperature = req.temperature;
    response.top_p = req.top_p;
    response.usage = Some(responses::response_usage(
        completion.usage.prompt_tokens,
        completion.usage.completion_tokens,
    ));
    let mut text = completion.text.clone();
    let mut output = None;
    if tools_enabled && let Some(reply) = tools::parse_tool_reply(&completion.text, allow_parallel)
    {
        match reply {
            ToolReply::Final(content) => text = content,
            ToolReply::Tools(calls) => {
                output = Some(
                    calls
                        .iter()
                        .enumerate()
                        .map(|(index, call)| {
                            responses::output_function_call(
                                &format!("fc_{}_{}", completion.request_id, index),
                                &format!(
                                    "call_{}_{}",
                                    bicycle_protocol::session::new_request_id(),
                                    index
                                ),
                                &call.name,
                                &call.arguments.to_string(),
                                OutputStatus::Completed,
                            )
                        })
                        .collect::<Vec<_>>(),
                );
            }
        }
    }
    response.output = output.unwrap_or_else(|| {
        vec![responses::output_message(
            &format!("msg_{}", completion.request_id),
            OutputStatus::Completed,
            vec![responses::output_message_part(text)],
        )]
    });
    response
}

struct BackgroundTask {
    abort: tokio::task::AbortHandle,
    done: watch::Sender<bool>,
}

fn background_tasks() -> &'static std::sync::Mutex<std::collections::HashMap<String, BackgroundTask>>
{
    static TASKS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, BackgroundTask>>,
    > = std::sync::OnceLock::new();
    TASKS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Map `text.format` onto a worker grammar.
fn responses_format_grammar(req: &CreateResponse) -> Result<Option<String>, String> {
    match req.text.as_ref().map(|text| &text.format) {
        None | Some(TextResponseFormatConfiguration::Text) => Ok(None),
        Some(TextResponseFormatConfiguration::JsonObject) => {
            Ok(Some(grammar::json_value_grammar()))
        }
        Some(TextResponseFormatConfiguration::JsonSchema(schema)) => {
            grammar::json_schema_grammar(&schema.schema)
                .map(Some)
                .map_err(|err| format!("invalid JSON schema: {err}"))
        }
    }
}

/// Map a Responses request onto the worker's generate request.
fn to_worker_request(
    req: &CreateResponse,
    model_id: &str,
    session_id: &str,
    api: &ApiConfig,
    grammar: Option<String>,
) -> GenerateRequest {
    let mut messages: Vec<ChatMessage> = Vec::with_capacity(2);
    if let Some(instructions) = &req.instructions {
        messages.push(ChatMessage {
            role: "system".into(),
            content: instructions.clone(),
        });
    }
    if let Ok(items) = tools::responses_input_messages(&req.input) {
        messages.extend(items);
    }
    GenerateRequest {
        session_id: session_id.to_owned(),
        model_id: model_id.to_owned(),
        messages,
        sampling: Some(SamplingParams {
            temperature: req.temperature.unwrap_or(api.sampling.temperature),
            top_p: req.top_p.unwrap_or(api.sampling.top_p),
            top_k: api.sampling.top_k,
            repeat_penalty: api.sampling.repeat_penalty,
            seed: 0,
            max_tokens: req.max_output_tokens.unwrap_or(api.default_max_tokens),
        }),
        grammar_gbnf: grammar.unwrap_or_default(),
        chat_template_override: String::new(),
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
    request_id: String,
    text: String,
    usage: bicycle_protocol::openai::Usage,
}

/// Aggregate the worker stream into one non-streaming response.
async fn collect(
    mut generation: Generation,
    stop: Option<Stop>,
    ttft: Duration,
    token_timeout: Duration,
    recorder: &mut TurnRecorder,
) -> Result<Completion, HttpResponse> {
    let request_id = generation.request_id.clone();
    let mut text = String::new();
    let mut timeout = ttft;

    let (usage, finish) = loop {
        match chat::next_event(&mut generation, timeout).await {
            PumpEvent::Started { .. } => timeout = token_timeout,
            PumpEvent::Token(token) => {
                timeout = token_timeout;
                text.push_str(&token);
            }
            PumpEvent::Finished { usage, finish } => break (usage, finish),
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
                return Err(openai_error(
                    StatusCode::GATEWAY_TIMEOUT,
                    "timeout",
                    "The worker did not answer in time.",
                    None,
                    Some("worker_timeout"),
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
                return Err(openai_error(
                    StatusCode::BAD_GATEWAY,
                    "server_error",
                    "The worker connection closed before the request finished.",
                    None,
                    Some("worker_disconnected"),
                ));
            }
        }
    };

    // A client stop sequence wins over the worker's own finish reason.
    let finish = if let Some(stop) = &stop
        && let Some(index) = stop_find(stop, &text)
    {
        text.truncate(index);
        OpenAiFinish::Stop
    } else {
        finish
    };

    let finish_name = finish_reason_name(finish);
    recorder
        .finish(
            &text,
            MessageStatus::Complete,
            finish_name,
            Some(usage.clone()),
            None,
        )
        .await;
    Ok(Completion {
        request_id,
        text,
        usage,
    })
}

/// Forward worker tokens as Responses API SSE events.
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
    cache: LocalCache,
) -> HttpResponse {
    let message_id = format!("msg_{}", generation.request_id);
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(32);

    tokio::spawn(async move {
        // Capture the guard so it lives exactly as long as this task.
        let _session_guard = session_guard;
        let mut generation = generation;
        let mut buffer = StopBuffer::new(stop.as_ref());
        let mut timeout = ttft;
        let mut emitted = String::new();

        // The skeleton announced in `response.created`.
        let mut response = responses::new_response(
            &id,
            &model,
            bicycle_protocol::time::now_unix(),
            ResponseStatus::InProgress,
        );
        let mut seq = 0u64;
        let created = responses::response_created(next_seq(&mut seq), response.clone());
        let _ = tx.send(Ok(build_event(created))).await;

        let mut item_open = false;
        'stream: loop {
            match chat::next_event(&mut generation, timeout).await {
                PumpEvent::Started { .. } => timeout = token_timeout,
                PumpEvent::Token(token) => {
                    timeout = token_timeout;
                    if !item_open {
                        item_open = true;
                        let item = responses::output_message(
                            &message_id,
                            OutputStatus::InProgress,
                            Vec::new(),
                        );
                        let item_event =
                            responses::response_output_item_added(next_seq(&mut seq), 0, item);
                        let part_event = responses::response_content_part_added(
                            next_seq(&mut seq),
                            &message_id,
                            0,
                            responses::output_part(""),
                        );
                        let _ = tx.send(Ok(build_event(item_event))).await;
                        let _ = tx.send(Ok(build_event(part_event))).await;
                    }
                    let (text, stopped) = buffer.push(&token);
                    if !text.is_empty() {
                        emitted.push_str(&text);
                        let event = responses::response_output_text_delta(
                            next_seq(&mut seq),
                            &message_id,
                            0,
                            text,
                        );
                        if tx.send(Ok(build_event(event))).await.is_err() {
                            recorder
                                .finish(&emitted, MessageStatus::Partial, "cancelled", None, None)
                                .await;
                            break 'stream;
                        }
                    }
                    if stopped {
                        finish_item(
                            &tx,
                            &mut seq,
                            &message_id,
                            &mut item_open,
                            &mut buffer,
                            &mut emitted,
                        )
                        .await;
                        let sequence = buffer.matched().map(str::to_owned);
                        finish_response(
                            &tx,
                            &mut seq,
                            &mut response,
                            &message_id,
                            &emitted,
                            OpenAiFinish::Stop,
                            sequence,
                            openai_usage(0, 0),
                            &mut recorder,
                            &cache,
                        )
                        .await;
                        break 'stream;
                    }
                }
                PumpEvent::Finished { usage, finish } => {
                    finish_item(
                        &tx,
                        &mut seq,
                        &message_id,
                        &mut item_open,
                        &mut buffer,
                        &mut emitted,
                    )
                    .await;
                    finish_response(
                        &tx,
                        &mut seq,
                        &mut response,
                        &message_id,
                        &emitted,
                        finish,
                        None,
                        usage,
                        &mut recorder,
                        &cache,
                    )
                    .await;
                    break 'stream;
                }
                PumpEvent::Failed { code, message } => {
                    fail_response(
                        &tx,
                        &mut seq,
                        &mut response,
                        &message_id,
                        &mut recorder,
                        &emitted,
                        &message,
                    )
                    .await;
                    let _ = code;
                    break 'stream;
                }
                PumpEvent::Timeout => {
                    fail_response(
                        &tx,
                        &mut seq,
                        &mut response,
                        &message_id,
                        &mut recorder,
                        &emitted,
                        "worker_timeout",
                    )
                    .await;
                    break 'stream;
                }
                PumpEvent::Disconnected => {
                    fail_response(
                        &tx,
                        &mut seq,
                        &mut response,
                        &message_id,
                        &mut recorder,
                        &emitted,
                        "worker_disconnected",
                    )
                    .await;
                    break 'stream;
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

/// Flush the stop buffer and close the output text part.
fn next_seq(seq: &mut u64) -> u64 {
    let current = *seq;
    *seq += 1;
    current
}

fn build_event(event: ResponseStreamEvent) -> Event {
    let data = serde_json::to_string(&event).expect("Responses events serialize");
    Event::default()
        .event(responses::event_name(&event))
        .data(data)
}

async fn finish_item(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    seq: &mut u64,
    message_id: &str,
    item_open: &mut bool,
    buffer: &mut StopBuffer<'_>,
    emitted: &mut String,
) {
    if !*item_open {
        *item_open = true;
        let item = responses::output_message(message_id, OutputStatus::InProgress, Vec::new());
        let added = responses::response_output_item_added(next_seq(seq), 0, item);
        let part = responses::response_content_part_added(
            next_seq(seq),
            message_id,
            0,
            responses::output_part(""),
        );
        let _ = tx.send(Ok(build_event(added))).await;
        let _ = tx.send(Ok(build_event(part))).await;
    }
    let tail = buffer.flush();
    if !tail.is_empty() {
        emitted.push_str(&tail);
        let event = responses::response_output_text_delta(next_seq(seq), message_id, 0, tail);
        let _ = tx.send(Ok(build_event(event))).await;
    }
    let done_event =
        responses::response_output_text_done(next_seq(seq), message_id, 0, emitted.clone());
    let part_event = responses::response_content_part_done(
        next_seq(seq),
        message_id,
        0,
        responses::output_part(emitted.clone()),
    );
    let _ = tx.send(Ok(build_event(done_event))).await;
    let _ = tx.send(Ok(build_event(part_event))).await;
}

#[allow(clippy::too_many_arguments)]
async fn finish_response(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    seq: &mut u64,
    response: &mut Response,
    message_id: &str,
    emitted: &str,
    finish: OpenAiFinish,
    stop_sequence: Option<String>,
    usage: bicycle_protocol::openai::Usage,
    recorder: &mut TurnRecorder,
    cache: &LocalCache,
) {
    let finish_name = finish_reason_name(finish);
    recorder
        .finish(
            emitted,
            MessageStatus::Complete,
            finish_name,
            Some(usage.clone()),
            None,
        )
        .await;

    let item = responses::output_message(
        message_id,
        OutputStatus::Completed,
        vec![responses::output_message_part(emitted)],
    );
    let item_event = responses::response_output_item_done(next_seq(seq), 0, item.clone());
    let _ = tx.send(Ok(build_event(item_event))).await;

    response.status = ResponseStatus::Completed;
    response.usage = Some(responses::response_usage(
        usage.prompt_tokens,
        usage.completion_tokens,
    ));
    if stop_sequence.is_some() {
        response.incomplete_details = Some(IncompleteDetails {
            reason: "stop_sequence".into(),
        });
    }
    // `response.completed` carries the full response, output included.
    response.output = vec![item];
    let completed_event = responses::response_completed(next_seq(seq), response.clone());
    let _ = tx.send(Ok(build_event(completed_event))).await;
    cache.save(response).await;
}

/// Record the failure and terminate the stream with `response.failed`.
#[allow(clippy::too_many_arguments)]
async fn fail_response(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    seq: &mut u64,
    response: &mut Response,
    message_id: &str,
    recorder: &mut TurnRecorder,
    emitted: &str,
    record_error: &str,
) {
    recorder
        .finish(
            emitted,
            MessageStatus::Error,
            "error",
            None,
            Some(record_error),
        )
        .await;
    response.status = ResponseStatus::Failed;
    response.error = Some(ResponseError {
        code: ResponseErrorCode::ServerError,
        message: record_error.to_owned(),
        misalignment: None,
        param: None,
        r#type: Some("server_error".into()),
    });
    response.output.push(responses::output_message(
        message_id,
        OutputStatus::Incomplete,
        Vec::new(),
    ));
    let failed_event = responses::response_failed(next_seq(seq), response.clone());
    let _ = tx.send(Ok(build_event(failed_event))).await;
}

/// Real-time SSE for tool-enabled Responses turns: streams text and
/// `function_call` item lifecycles incrementally as tokens arrive, persists
/// the completed response before `response.completed`, and ends with `[DONE]`.
#[allow(clippy::too_many_arguments)]
fn stream_tool_response(
    generation: Generation,
    id: String,
    model: String,
    stop: Option<Stop>,
    instructions: Option<String>,
    mut recorder: TurnRecorder,
    ttft: Duration,
    token_timeout: Duration,
    session_guard: Option<OwnedMutexGuard<()>>,
    cache: LocalCache,
) -> HttpResponse {
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(32);

    tokio::spawn(async move {
        let _session_guard = session_guard;
        let mut generation = generation;
        let mut buffer = StopBuffer::new(stop.as_ref());
        let mut parser = ToolEnvelopeStream::new();
        let mut timeout = ttft;
        let mut emitter = ToolResponsesEmitter::new(&id, &model, instructions);

        let _ = send_responses_batch(&tx, emitter.created()).await;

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
                    let events = emitter.push(parsed);
                    if !send_responses_batch(&tx, events).await {
                        recorder
                            .finish("", MessageStatus::Partial, "cancelled", None, None)
                            .await;
                        return;
                    }
                    if stopped {
                        let events = emitter.close_open();
                        let _ = send_responses_batch(&tx, events).await;
                        let usage = openai_usage(0, 0);
                        emitter.response.status = ResponseStatus::Completed;
                        emitter.response.usage = Some(responses::response_usage(
                            usage.prompt_tokens,
                            usage.completion_tokens,
                        ));
                        recorder
                            .finish("", MessageStatus::Complete, "stop", Some(usage), None)
                            .await;
                        cache.save(&emitter.response).await;
                        let done = responses::response_completed(
                            emitter.next_seq(),
                            emitter.response.clone(),
                        );
                        let _ = send_responses_batch(&tx, vec![done]).await;
                        let _ = tx.send(Ok(Event::default().data(SSE_DONE))).await;
                        return;
                    }
                }
                PumpEvent::Finished { usage, finish } => {
                    let tail = buffer.flush();
                    let mut parsed = parser.push(&tail);
                    parsed.extend(parser.finish());
                    let mut events = emitter.push(parsed);
                    events.extend(emitter.close_open());
                    let _ = send_responses_batch(&tx, events).await;

                    emitter.response.status = ResponseStatus::Completed;
                    emitter.response.usage = Some(responses::response_usage(
                        usage.prompt_tokens,
                        usage.completion_tokens,
                    ));
                    if emitter.has_tools {
                        recorder
                            .finish("", MessageStatus::Complete, "tool_calls", Some(usage), None)
                            .await;
                    } else {
                        let text = emitter.all_text.clone();
                        recorder
                            .finish(
                                &text,
                                MessageStatus::Complete,
                                finish_reason_name(finish),
                                Some(usage),
                                None,
                            )
                            .await;
                    }
                    // Persist before announcing completion so a client that
                    // receives `response.completed` can immediately GET the id.
                    cache.save(&emitter.response).await;
                    let done =
                        responses::response_completed(emitter.next_seq(), emitter.response.clone());
                    let _ = send_responses_batch(&tx, vec![done]).await;
                    break 'stream;
                }
                PumpEvent::Failed { code, message } => {
                    recorder
                        .finish("", MessageStatus::Error, "error", None, Some(&message))
                        .await;
                    emitter.response.output.clear();
                    let mut seq = emitter.seq;
                    fail_response(
                        &tx,
                        &mut seq,
                        &mut emitter.response,
                        &format!("msg_{}", generation.request_id),
                        &mut recorder,
                        "",
                        &message,
                    )
                    .await;
                    let _ = code;
                    break 'stream;
                }
                PumpEvent::Timeout => {
                    emitter.response.output.clear();
                    let mut seq = emitter.seq;
                    fail_response(
                        &tx,
                        &mut seq,
                        &mut emitter.response,
                        &format!("msg_{}", generation.request_id),
                        &mut recorder,
                        "",
                        "worker_timeout",
                    )
                    .await;
                    break 'stream;
                }
                PumpEvent::Disconnected => {
                    emitter.response.output.clear();
                    let mut seq = emitter.seq;
                    fail_response(
                        &tx,
                        &mut seq,
                        &mut emitter.response,
                        &format!("msg_{}", generation.request_id),
                        &mut recorder,
                        "",
                        "worker_disconnected",
                    )
                    .await;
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

async fn send_responses_batch(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    events: Vec<ResponseStreamEvent>,
) -> bool {
    for event in events {
        if tx.send(Ok(build_event(event))).await.is_err() {
            return false;
        }
    }
    true
}

enum OpenResponsesItem {
    Text {
        item_id: String,
        text: String,
    },
    Tool {
        item_id: String,
        call_id: String,
        name: String,
        args: String,
    },
}

struct ToolResponsesEmitter {
    seq: u64,
    output_index: u32,
    response: Response,
    open: Option<OpenResponsesItem>,
    all_text: String,
    has_tools: bool,
}

impl ToolResponsesEmitter {
    fn new(id: &str, model: &str, instructions: Option<String>) -> Self {
        let mut response = responses::new_response(
            id,
            model,
            bicycle_protocol::time::now_unix(),
            ResponseStatus::InProgress,
        );
        response.instructions = instructions.map(Instructions::Text);
        Self {
            seq: 0,
            output_index: 0,
            response,
            open: None,
            all_text: String::new(),
            has_tools: false,
        }
    }

    fn next_seq(&mut self) -> u64 {
        next_seq(&mut self.seq)
    }

    fn created(&mut self) -> Vec<ResponseStreamEvent> {
        vec![responses::response_created(
            next_seq(&mut self.seq),
            self.response.clone(),
        )]
    }

    fn close_open(&mut self) -> Vec<ResponseStreamEvent> {
        let Some(open) = self.open.take() else {
            return Vec::new();
        };
        let mut events = Vec::new();
        match open {
            OpenResponsesItem::Text { item_id, text } => {
                let idx = self.output_index;
                events.push(responses::response_output_text_done(
                    next_seq(&mut self.seq),
                    &item_id,
                    idx,
                    text.clone(),
                ));
                events.push(responses::response_content_part_done(
                    next_seq(&mut self.seq),
                    &item_id,
                    idx,
                    responses::output_part(text.clone()),
                ));
                let item = responses::output_message(
                    &item_id,
                    OutputStatus::Completed,
                    vec![responses::output_message_part(text)],
                );
                events.push(responses::response_output_item_done(
                    next_seq(&mut self.seq),
                    idx,
                    item.clone(),
                ));
                self.response.output.push(item);
            }
            OpenResponsesItem::Tool {
                item_id,
                call_id,
                name,
                mut args,
            } => {
                let idx = self.output_index;
                if args.is_empty() {
                    args = "{}".to_owned();
                    events.push(responses::response_function_call_arguments_delta(
                        next_seq(&mut self.seq),
                        &item_id,
                        idx,
                        args.clone(),
                    ));
                }
                events.push(responses::response_function_call_arguments_done(
                    next_seq(&mut self.seq),
                    &item_id,
                    Some(name.clone()),
                    idx,
                    args.clone(),
                ));
                let item = responses::output_function_call(
                    &item_id,
                    &call_id,
                    &name,
                    &args,
                    OutputStatus::Completed,
                );
                events.push(responses::response_output_item_done(
                    next_seq(&mut self.seq),
                    idx,
                    item.clone(),
                ));
                self.response.output.push(item);
            }
        }
        self.output_index += 1;
        events
    }

    fn push(&mut self, incoming: Vec<EnvelopeStreamEvent>) -> Vec<ResponseStreamEvent> {
        let mut out = Vec::new();
        for event in incoming {
            match event {
                EnvelopeStreamEvent::TextDelta(text) => {
                    if matches!(self.open, Some(OpenResponsesItem::Tool { .. })) {
                        out.extend(self.close_open());
                    }
                    if self.open.is_none() {
                        let item_id = format!(
                            "msg_{}_{}",
                            bicycle_protocol::session::new_request_id(),
                            self.output_index
                        );
                        let idx = self.output_index;
                        out.push(responses::response_output_item_added(
                            next_seq(&mut self.seq),
                            idx,
                            responses::output_message(
                                &item_id,
                                OutputStatus::InProgress,
                                Vec::new(),
                            ),
                        ));
                        out.push(responses::response_content_part_added(
                            next_seq(&mut self.seq),
                            &item_id,
                            idx,
                            responses::output_part(""),
                        ));
                        self.open = Some(OpenResponsesItem::Text {
                            item_id,
                            text: String::new(),
                        });
                    }
                    if let Some(OpenResponsesItem::Text { item_id, text: acc }) = &mut self.open {
                        let idx = self.output_index;
                        acc.push_str(&text);
                        self.all_text.push_str(&text);
                        out.push(responses::response_output_text_delta(
                            next_seq(&mut self.seq),
                            item_id,
                            idx,
                            text,
                        ));
                    }
                }
                EnvelopeStreamEvent::ToolStart { name, .. } => {
                    out.extend(self.close_open());
                    let idx = self.output_index;
                    let item_id = format!("fc_{}", bicycle_protocol::session::new_request_id());
                    let call_id = format!("call_{}", bicycle_protocol::session::new_request_id());
                    out.push(responses::response_output_item_added(
                        next_seq(&mut self.seq),
                        idx,
                        responses::output_function_call(
                            &item_id,
                            &call_id,
                            &name,
                            "",
                            OutputStatus::InProgress,
                        ),
                    ));
                    self.open = Some(OpenResponsesItem::Tool {
                        item_id,
                        call_id,
                        name,
                        args: String::new(),
                    });
                    self.has_tools = true;
                }
                EnvelopeStreamEvent::ToolArgsDelta { delta, .. } => {
                    if let Some(OpenResponsesItem::Tool { item_id, args, .. }) = &mut self.open {
                        let idx = self.output_index;
                        args.push_str(&delta);
                        out.push(responses::response_function_call_arguments_delta(
                            next_seq(&mut self.seq),
                            item_id,
                            idx,
                            delta,
                        ));
                    }
                }
                EnvelopeStreamEvent::ToolEnd { .. } => {
                    out.extend(self.close_open());
                }
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Stored responses (`store`, `previous_response_id`, `/responses/{id}`…)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct LocalCache {
    store: Arc<SessionStore>,
    id: String,
    model: String,
    input_items: Value,
    /// Context sent to the model before this turn's output (system prompt +
    /// chained/session history + current input).
    context: Vec<ChatMessage>,
    enabled: bool,
}

impl LocalCache {
    async fn save(&self, response: &Response) {
        if !self.enabled {
            return;
        }
        let body = match serde_json::to_value(response) {
            Ok(body) => body,
            Err(err) => {
                tracing::warn!(%err, "cannot serialize response for storage");
                return;
            }
        };
        let mut messages = self.context.clone();
        if let Some(reply) = assistant_text(&response.output) {
            messages.push(ChatMessage {
                role: "assistant".into(),
                content: reply,
            });
        }
        let status = body
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("completed")
            .to_owned();
        let record = StoredResponse {
            id: self.id.clone(),
            model: self.model.clone(),
            status,
            body,
            input_items: self.input_items.clone(),
            context_messages: serde_json::to_value(
                messages
                    .iter()
                    .map(|m| (&m.role, &m.content))
                    .collect::<Vec<_>>(),
            )
            .unwrap_or(Value::Null),
            provider: String::new(),
            upstream_id: String::new(),
        };
        if let Err(err) = self.store.put_stored_response(&record).await {
            tracing::warn!(%err, id = %record.id, "failed to store response");
        }
    }
}

/// Synthesize a valid Responses SSE lifecycle from a stored response body.
/// While the background task is still running, waits (polling SQLite) for a
/// terminal status before emitting item events and the terminal event.
async fn stored_response_sse(
    store: Arc<SessionStore>,
    id: String,
    initial: Option<Response>,
) -> HttpResponse {
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(32);
    tokio::spawn(async move {
        let mut seq = 0u64;
        if let Some(mut initial) = initial.clone() {
            initial.status = ResponseStatus::InProgress;
            initial.output = Vec::new();
            let ev = responses::response_created(next_seq(&mut seq), initial);
            let _ = tx.send(Ok(build_event(ev))).await;
        }

        // Poll until a terminal status is stored (fast path: already terminal).
        let terminal = {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
            loop {
                match store.get_stored_response(&id).await {
                    Ok(Some(record))
                        if !matches!(record.status.as_str(), "in_progress" | "queued") =>
                    {
                        break Some(record.body);
                    }
                    _ => {}
                }
                if tokio::time::Instant::now() >= deadline {
                    break None;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };

        let has_initial = initial.is_some();
        let body = terminal.or_else(|| initial.and_then(|r| serde_json::to_value(r).ok()));
        if let Some(body) = body
            && let Ok(parsed) = serde_json::from_value::<Response>(body)
        {
            for event in body_to_stream_events(&parsed, &mut seq, !has_initial) {
                if tx.send(Ok(build_event(event))).await.is_err() {
                    return;
                }
            }
        }
        let _ = tx.send(Ok(Event::default().data(SSE_DONE))).await;
    });
    Sse::new(ReceiverStream::new(rx))
        .keep_alive(KeepAlive::default())
        .into_response()
}

fn body_to_stream_events(
    response: &Response,
    seq: &mut u64,
    include_created: bool,
) -> Vec<ResponseStreamEvent> {
    let mut events = Vec::new();
    if include_created {
        let mut skeleton = response.clone();
        skeleton.output = Vec::new();
        skeleton.status = ResponseStatus::InProgress;
        events.push(responses::response_created(next_seq(seq), skeleton));
    }

    for (index, item) in response.output.iter().enumerate() {
        let index = index as u32;
        let value = serde_json::to_value(item).unwrap_or(Value::Null);
        match value.get("type").and_then(Value::as_str) {
            Some("function_call") => {
                let item_id = value
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("fc_replay")
                    .to_owned();
                let call_id = value
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let name = value
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let args = value
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}")
                    .to_owned();
                events.push(responses::response_output_item_added(
                    next_seq(seq),
                    index,
                    responses::output_function_call(
                        &item_id,
                        &call_id,
                        &name,
                        "",
                        OutputStatus::InProgress,
                    ),
                ));
                if !args.is_empty() {
                    events.push(responses::response_function_call_arguments_delta(
                        next_seq(seq),
                        &item_id,
                        index,
                        args.clone(),
                    ));
                }
                events.push(responses::response_function_call_arguments_done(
                    next_seq(seq),
                    &item_id,
                    Some(name.clone()),
                    index,
                    args.clone(),
                ));
                events.push(responses::response_output_item_done(
                    next_seq(seq),
                    index,
                    responses::output_function_call(
                        &item_id,
                        &call_id,
                        &name,
                        &args,
                        OutputStatus::Completed,
                    ),
                ));
            }
            _ => {
                let item_id = value
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("msg_replay")
                    .to_owned();
                let text = assistant_text(std::slice::from_ref(item)).unwrap_or_default();
                events.push(responses::response_output_item_added(
                    next_seq(seq),
                    index,
                    responses::output_message(&item_id, OutputStatus::InProgress, Vec::new()),
                ));
                events.push(responses::response_content_part_added(
                    next_seq(seq),
                    &item_id,
                    index,
                    responses::output_part(""),
                ));
                if !text.is_empty() {
                    events.push(responses::response_output_text_delta(
                        next_seq(seq),
                        &item_id,
                        index,
                        text.clone(),
                    ));
                }
                events.push(responses::response_output_text_done(
                    next_seq(seq),
                    &item_id,
                    index,
                    text.clone(),
                ));
                events.push(responses::response_content_part_done(
                    next_seq(seq),
                    &item_id,
                    index,
                    responses::output_part(text),
                ));
                events.push(responses::response_output_item_done(
                    next_seq(seq),
                    index,
                    item.clone(),
                ));
            }
        }
    }

    match response.status {
        ResponseStatus::Failed => {
            events.push(responses::response_failed(next_seq(seq), response.clone()));
        }
        _ => {
            events.push(responses::response_completed(
                next_seq(seq),
                response.clone(),
            ));
        }
    }
    events
}

fn input_items_value(messages: &[ChatMessage]) -> Value {
    Value::Array(
        messages
            .iter()
            .enumerate()
            .map(|(index, m)| {
                json!({
                    "type": "message",
                    "id": format!("msg_in_{index}"),
                    "role": m.role,
                    "status": "completed",
                    "content": [{"type": "input_text", "text": m.content}],
                })
            })
            .collect(),
    )
}

fn assistant_text(output: &[bicycle_protocol::responses::OutputItem]) -> Option<String> {
    let mut text = String::new();
    for item in output {
        let value = serde_json::to_value(item).ok()?;
        match value.get("type").and_then(Value::as_str) {
            Some("message") => {
                if let Some(parts) = value.get("content").and_then(Value::as_array) {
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
                let name = value.get("name").and_then(Value::as_str).unwrap_or("");
                let args = value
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
    (!text.is_empty()).then_some(text)
}

fn input_items_list(items: &Value) -> Value {
    let empty = Vec::new();
    let arr = items.as_array().unwrap_or(&empty);
    let ids: Vec<&str> = arr
        .iter()
        .filter_map(|item| item.get("id").and_then(Value::as_str))
        .collect();
    json!({
        "object": "list",
        "first_id": ids.first(),
        "last_id": ids.last(),
        "has_more": false,
        "data": arr,
    })
}

#[derive(Debug, Default, Deserialize)]
pub struct RetrieveQuery {
    #[serde(default)]
    pub stream: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub struct InputItemsQuery {
    #[serde(default)]
    pub limit: Option<u32>,
}

fn response_not_found(id: &str) -> HttpResponse {
    openai_error(
        StatusCode::NOT_FOUND,
        "invalid_request_error",
        format!("Response with id '{id}' not found."),
        Some("id"),
        Some("response_not_found"),
    )
}

fn openai_upstreams(state: &AppState, preferred: &str) -> Vec<crate::config::UpstreamProvider> {
    let mut providers: Vec<_> = state
        .config
        .upstreams
        .iter()
        .filter(|p| p.kind == UpstreamKind::OpenAi)
        .cloned()
        .collect();
    if !preferred.is_empty() {
        providers.sort_by_key(|p| if p.name == preferred { 0 } else { 1 });
    }
    providers
}

/// `GET /v1/responses/{response_id}` — local stored response or proxied to a
/// native OpenAI upstream (`?stream=true` streams upstream retrieval events).
pub async fn retrieve_response(
    State(state): State<AppState>,
    Path(response_id): Path<String>,
    Query(query): Query<RetrieveQuery>,
) -> HttpResponse {
    let cached = state
        .sessions
        .get_stored_response(&response_id)
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(%err, "stored response lookup failed");
            None
        });
    if let Some(record) = &cached
        && record.provider.is_empty()
    {
        if query.stream == Some(true) {
            return stored_response_sse(state.sessions.clone(), response_id, None).await;
        }
        return Json(record.body.clone()).into_response();
    }

    let preferred = cached
        .as_ref()
        .map(|r| r.provider.as_str())
        .unwrap_or_default();
    let upstream_id = cached
        .as_ref()
        .map(|r| r.upstream_id.as_str())
        .filter(|id| !id.is_empty())
        .unwrap_or(&response_id);
    for provider in openai_upstreams(&state, preferred) {
        let query_str = if query.stream == Some(true) {
            Some("stream=true")
        } else {
            None
        };
        let resp = upstream::responses_retrieve(&provider, upstream_id, query_str).await;
        if resp.status() != StatusCode::NOT_FOUND {
            return resp;
        }
    }
    response_not_found(&response_id)
}

/// `DELETE /v1/responses/{response_id}` — removes the local row and/or deletes
/// the upstream response.
pub async fn delete_response(
    State(state): State<AppState>,
    Path(response_id): Path<String>,
) -> HttpResponse {
    let cached = state
        .sessions
        .get_stored_response(&response_id)
        .await
        .unwrap_or(None);
    if let Some(record) = &cached
        && record.provider.is_empty()
    {
        return match state.sessions.delete_stored_response(&response_id).await {
            Ok(true) => Json(json!({
                "id": response_id,
                "object": "response.deleted",
                "deleted": true,
            }))
            .into_response(),
            _ => response_not_found(&response_id),
        };
    }

    let upstream_id = cached
        .as_ref()
        .map(|r| r.upstream_id.as_str())
        .filter(|id| !id.is_empty())
        .unwrap_or(&response_id);
    let preferred = cached
        .as_ref()
        .map(|r| r.provider.as_str())
        .unwrap_or_default();
    for provider in openai_upstreams(&state, preferred) {
        let resp = upstream::responses_delete(&provider, upstream_id).await;
        if resp.status() != StatusCode::NOT_FOUND {
            if resp.status().is_success() {
                let _ = state.sessions.delete_stored_response(&response_id).await;
            }
            return resp;
        }
    }
    response_not_found(&response_id)
}

/// `POST /v1/responses/{response_id}/cancel`.
pub async fn cancel_response(
    State(state): State<AppState>,
    Path(response_id): Path<String>,
) -> HttpResponse {
    let cached = state
        .sessions
        .get_stored_response(&response_id)
        .await
        .unwrap_or(None);
    if let Some(record) = &cached
        && record.provider.is_empty()
    {
        let active = background_tasks()
            .lock()
            .expect("background tasks lock")
            .get(&response_id)
            .map(|task| (task.abort.clone(), task.done.clone()));
        if let Some((abort, done)) = active {
            abort.abort();
            background_tasks()
                .lock()
                .expect("background tasks lock")
                .remove(&response_id);
            let body = match serde_json::from_value::<Response>(record.body.clone()) {
                Ok(mut parsed) => {
                    parsed.status = ResponseStatus::Cancelled;
                    serde_json::to_value(&parsed).unwrap_or(record.body.clone())
                }
                Err(_) => {
                    let mut value = record.body.clone();
                    value["status"] = Value::String("cancelled".into());
                    value
                }
            };
            let updated = StoredResponse {
                status: "cancelled".into(),
                body: body.clone(),
                ..record.clone()
            };
            let _ = state.sessions.put_stored_response(&updated).await;
            done.send_replace(true);
            return Json(body).into_response();
        }
        if record.status == "cancelled" {
            return Json(record.body.clone()).into_response();
        }
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "Only responses created with `background: true` can be cancelled.",
            Some("id"),
            Some("response_not_in_background"),
        );
    }

    let upstream_id = cached
        .as_ref()
        .map(|r| r.upstream_id.as_str())
        .filter(|id| !id.is_empty())
        .unwrap_or(&response_id);
    let preferred = cached
        .as_ref()
        .map(|r| r.provider.as_str())
        .unwrap_or_default();
    for provider in openai_upstreams(&state, preferred) {
        let resp = upstream::responses_cancel(&provider, upstream_id).await;
        if resp.status() != StatusCode::NOT_FOUND {
            return resp;
        }
    }
    response_not_found(&response_id)
}

/// `GET /v1/responses/{response_id}/input_items`.
pub async fn list_response_input_items(
    State(state): State<AppState>,
    Path(response_id): Path<String>,
    Query(_query): Query<InputItemsQuery>,
) -> HttpResponse {
    let cached = state
        .sessions
        .get_stored_response(&response_id)
        .await
        .unwrap_or(None);
    if let Some(record) = &cached
        && record.provider.is_empty()
    {
        return Json(input_items_list(&record.input_items)).into_response();
    }

    let upstream_id = cached
        .as_ref()
        .map(|r| r.upstream_id.as_str())
        .filter(|id| !id.is_empty())
        .unwrap_or(&response_id);
    let preferred = cached
        .as_ref()
        .map(|r| r.provider.as_str())
        .unwrap_or_default();
    for provider in openai_upstreams(&state, preferred) {
        let resp = upstream::responses_input_items(&provider, upstream_id, None).await;
        if resp.status() != StatusCode::NOT_FOUND {
            return resp;
        }
    }
    if let Some(record) = &cached {
        // Cached record exists locally even if upstream no longer lists items.
        return Json(input_items_list(&record.input_items)).into_response();
    }
    response_not_found(&response_id)
}
