//! OpenAI-compatible Responses API (`POST /v1/responses`).
//!
//! Text subset of the Responses API: `input` (plain text or message items),
//! `instructions`, sampling and stop sequences. Tools, reasoning and
//! background mode are rejected. Everything runs through the same chat
//! pipeline ([`crate::inference::chat`]); this module only reshapes the wire format.

use std::{convert::Infallible, time::Duration};

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::sse::KeepAlive,
    response::{IntoResponse, Response as HttpResponse, sse::Event, sse::Sse},
};
use bicycle_protocol::{
    openai::{FinishReason as OpenAiFinish, Stop},
    responses::{
        InputItem, OutputMessage, OutputText, Response, ResponseStatus, ResponseStreamEvent,
        ResponseUsage, ResponsesRequest, SSE_DONE,
    },
    v1::{ChatMessage, GenerateRequest, SamplingParams},
};
use tokio::sync::{OwnedMutexGuard, mpsc};
use tokio_stream::wrappers::ReceiverStream;

use crate::{
    api::{
        OpenAiJson,
        errors::{chat_error_response, openai_error, worker_error},
        sse::StopBuffer,
    },
    config::ApiConfig,
    control::worker_link::Generation,
    conversations::store::MessageStatus,
    inference::chat::{self, PumpEvent, TurnRecorder},
    state::AppState,
};
/// `POST /v1/responses`: OpenAI Responses API, non-streaming or SSE.
pub async fn responses(
    State(state): State<AppState>,
    OpenAiJson(req): OpenAiJson<ResponsesRequest>,
) -> HttpResponse {
    if state.repo.get(&req.model).is_none() {
        return openai_error(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            format!("The model `{}` does not exist.", req.model),
            Some("model"),
            Some("model_not_found"),
        );
    }
    if req.tools.as_ref().is_some_and(|tools| !tools.is_null()) {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "Tool calling is not supported yet.",
            Some("tools"),
            Some("unsupported_parameter"),
        );
    }
    let Some(input) = &req.input else {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "`input` is required.",
            Some("input"),
            Some("missing_required_parameter"),
        );
    };

    // Map input items onto chat messages; only message items are served.
    let mut messages: Vec<ChatMessage> = Vec::new();
    if let Some(instructions) = &req.instructions {
        messages.push(ChatMessage {
            role: "system".into(),
            content: instructions.clone(),
        });
    }
    for item in input.items() {
        if !is_message_item(&item) {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                format!(
                    "Input items of type {:?} are not supported.",
                    item.kind.as_deref().unwrap_or("unknown")
                ),
                Some("input"),
                Some("unsupported_parameter"),
            );
        }
        let role = match item.role.as_deref().unwrap_or("user") {
            "system" | "developer" => "system",
            "assistant" => "assistant",
            _ => "user",
        };
        messages.push(ChatMessage {
            role: role.into(),
            content: item.text(),
        });
    }

    let explicit_session = req.session_id.is_some();
    let session_id = req.session_id.clone().unwrap_or_else(|| "default".into());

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
    let stop = req.stop.clone();
    let model = req.model.clone();
    let ttft = Duration::from_secs(state.config.api.ttft_timeout_secs);
    let token_timeout = Duration::from_secs(state.config.api.token_timeout_secs);

    let mut worker_request = to_worker_request(&req, &session_id, &state.config.api);
    // Replay stored history when the client sends only the new user message.
    if explicit_session && messages.len() == 1 {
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
    let history_budget =
        chat::history_budget(state.config.worker.default_ctx, max_tokens);
    worker_request.messages =
        chat::fit_messages(std::mem::take(&mut worker_request.messages), history_budget);

    let mut recorder = TurnRecorder::new(
        state.sessions.clone(),
        session_id.clone(),
        model.clone(),
        String::new(),
        // The newest user message is the one this turn adds.
        messages
            .iter()
            .rev()
            .find(|m| m.role == "user")
            .map(|m| m.content.clone()),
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

    let id = format!("resp_{}", generation.request_id);
    if streaming {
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
    } else {
        match collect(generation, stop, ttft, token_timeout, &mut recorder).await {
            Ok(completion) => {
                let usage = ResponseUsage::new(
                    completion.usage.prompt_tokens,
                    completion.usage.completion_tokens,
                );
                let mut response = Response::new(id, model, bicycle_protocol::time::now_unix());
                response.instructions = req.instructions.clone();
                response.max_output_tokens = req.max_output_tokens;
                response.temperature = req.temperature;
                response.top_p = req.top_p;
                response.status = ResponseStatus::Completed;
                response.usage = Some(usage);
                let mut message = OutputMessage::new(format!("msg_{}", completion.request_id));
                message.status = "completed".into();
                message.content.push(OutputText::new(completion.text));
                response.output.push(message);
                Json(response).into_response()
            }
            Err(response) => response,
        }
    }
}

fn is_message_item(item: &InputItem) -> bool {
    item.kind.as_deref().is_none_or(|kind| kind == "message")
}

/// Map a Responses request onto the worker's generate request.
fn to_worker_request(req: &ResponsesRequest, session_id: &str, api: &ApiConfig) -> GenerateRequest {
    let mut messages: Vec<ChatMessage> = Vec::with_capacity(2);
    if let Some(instructions) = &req.instructions {
        messages.push(ChatMessage {
            role: "system".into(),
            content: instructions.clone(),
        });
    }
    if let Some(input) = &req.input {
        for item in input.items() {
            let role = match item.role.as_deref().unwrap_or("user") {
                "system" | "developer" => "system",
                "assistant" => "assistant",
                _ => "user",
            };
            messages.push(ChatMessage {
                role: role.into(),
                content: item.text(),
            });
        }
    }
    GenerateRequest {
        session_id: session_id.to_owned(),
        model_id: req.model.clone(),
        messages,
        sampling: Some(SamplingParams {
            temperature: req.temperature.unwrap_or(api.sampling.temperature),
            top_p: req.top_p.unwrap_or(api.sampling.top_p),
            top_k: api.sampling.top_k,
            repeat_penalty: api.sampling.repeat_penalty,
            seed: 0,
            max_tokens: req.max_output_tokens.unwrap_or(api.default_max_tokens),
        }),
        grammar_gbnf: String::new(),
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
        && let Some(index) = stop.find(&text)
    {
        text.truncate(index);
        OpenAiFinish::Stop
    } else {
        finish
    };

    let finish_name = finish.as_str();
    recorder
        .finish(
            &text,
            MessageStatus::Complete,
            finish_name,
            Some(usage),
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
    session_guard: OwnedMutexGuard<()>,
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
        let mut response = Response::new(&id, &model, bicycle_protocol::time::now_unix());
        response.status = ResponseStatus::InProgress;
        let send = |event: &ResponseStreamEvent| {
            let data = serde_json::to_string(event).expect("Responses events serialize");
            Event::default().event(event.event_name()).data(data)
        };
        let _ = tx
            .send(Ok(send(&ResponseStreamEvent::ResponseCreated {
                response: response.clone(),
            })))
            .await;

        let mut item_open = false;
        'stream: loop {
            match chat::next_event(&mut generation, timeout).await {
                PumpEvent::Started { .. } => timeout = token_timeout,
                PumpEvent::Token(token) => {
                    timeout = token_timeout;
                    if !item_open {
                        item_open = true;
                        let mut item = OutputMessage::new(&message_id);
                        item.status = "in_progress".into();
                        let _ = tx
                            .send(Ok(send(&ResponseStreamEvent::ResponseOutputItemDone {
                                output_index: 0,
                                item,
                            })))
                            .await;
                        let _ = tx
                            .send(Ok(send(&ResponseStreamEvent::ResponseContentPartAdded {
                                item_id: message_id.clone(),
                                output_index: 0,
                                content_index: 0,
                                part: OutputText::new(""),
                            })))
                            .await;
                    }
                    let (text, stopped) = buffer.push(&token);
                    if !text.is_empty() {
                        emitted.push_str(&text);
                        if tx
                            .send(Ok(send(&ResponseStreamEvent::ResponseOutputTextDelta {
                                item_id: message_id.clone(),
                                output_index: 0,
                                content_index: 0,
                                delta: text,
                            })))
                            .await
                            .is_err()
                        {
                            recorder
                                .finish(&emitted, MessageStatus::Partial, "cancelled", None, None)
                                .await;
                            break 'stream;
                        }
                    }
                    if stopped {
                        finish_item(&tx, &send, &message_id, &mut buffer, &mut emitted).await;
                        let sequence = buffer.matched().map(str::to_owned);
                        finish_response(
                            &tx,
                            &send,
                            &mut response,
                            &message_id,
                            &emitted,
                            OpenAiFinish::Stop,
                            sequence,
                            bicycle_protocol::openai::Usage::new(0, 0),
                            &mut recorder,
                        )
                        .await;
                        break 'stream;
                    }
                }
                PumpEvent::Finished { usage, finish } => {
                    finish_item(&tx, &send, &message_id, &mut buffer, &mut emitted).await;
                    finish_response(
                        &tx,
                        &send,
                        &mut response,
                        &message_id,
                        &emitted,
                        finish,
                        None,
                        usage,
                        &mut recorder,
                    )
                    .await;
                    break 'stream;
                }
                PumpEvent::Failed { code, message } => {
                    fail_response(
                        &tx,
                        &send,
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
                        &send,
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
                        &send,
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
async fn finish_item(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    send: &impl Fn(&ResponseStreamEvent) -> Event,
    message_id: &str,
    buffer: &mut StopBuffer<'_>,
    emitted: &mut String,
) {
    let tail = buffer.flush();
    if !tail.is_empty() {
        emitted.push_str(&tail);
        let _ = tx
            .send(Ok(send(&ResponseStreamEvent::ResponseOutputTextDelta {
                item_id: message_id.to_owned(),
                output_index: 0,
                content_index: 0,
                delta: tail,
            })))
            .await;
    }
    let _ = tx
        .send(Ok(send(&ResponseStreamEvent::ResponseOutputTextDone {
            item_id: message_id.to_owned(),
            output_index: 0,
            content_index: 0,
            text: emitted.clone(),
        })))
        .await;
    let _ = tx
        .send(Ok(send(&ResponseStreamEvent::ResponseContentPartDone {
            item_id: message_id.to_owned(),
            output_index: 0,
            content_index: 0,
            part: OutputText::new(emitted.clone()),
        })))
        .await;
}

#[allow(clippy::too_many_arguments)]
async fn finish_response(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    send: &impl Fn(&ResponseStreamEvent) -> Event,
    response: &mut Response,
    message_id: &str,
    emitted: &str,
    finish: OpenAiFinish,
    stop_sequence: Option<String>,
    usage: bicycle_protocol::openai::Usage,
    recorder: &mut TurnRecorder,
) {
    let finish_name = finish.as_str();
    recorder
        .finish(
            emitted,
            MessageStatus::Complete,
            finish_name,
            Some(usage),
            None,
        )
        .await;

    let mut item = OutputMessage::new(message_id);
    item.status = "completed".into();
    item.content.push(OutputText::new(emitted));
    let _ = tx
        .send(Ok(send(&ResponseStreamEvent::ResponseOutputItemDone {
            output_index: 0,
            item: item.clone(),
        })))
        .await;

    response.status = ResponseStatus::Completed;
    response.usage = Some(ResponseUsage::from_usage(usage));
    if let Some(sequence) = stop_sequence {
        response.incomplete_details = Some(serde_json::json!({
            "reason": "stop_sequence",
            "sequence": sequence,
        }));
    }
    // `response.completed` carries the full response, output included.
    response.output = vec![item];
    let _ = tx
        .send(Ok(send(&ResponseStreamEvent::ResponseCompleted {
            response: response.clone(),
        })))
        .await;
}

/// Record the failure and terminate the stream with `response.failed`.
#[allow(clippy::too_many_arguments)]
async fn fail_response(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    send: &impl Fn(&ResponseStreamEvent) -> Event,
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
    response.error = Some(serde_json::json!({
        "message": record_error,
        "type": "server_error",
    }));
    let mut item = OutputMessage::new(message_id);
    item.status = "incomplete".into();
    response.output.push(item);
    let _ = tx
        .send(Ok(send(&ResponseStreamEvent::ResponseFailed {
            response: response.clone(),
        })))
        .await;
}
