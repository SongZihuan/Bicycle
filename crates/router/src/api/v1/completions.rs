//! OpenAI-compatible legacy text completions (`POST /v1/completions`).
//!
//! The prompt is wrapped as a single user message and goes through the chat
//! pipeline — including the model's chat template, since raw completion is
//! not expressible in the worker protocol. Documented in `docs/http-api.md`.

use std::{convert::Infallible, time::Duration};

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::sse::KeepAlive,
    response::{IntoResponse, Response, sse::Event, sse::Sse},
};
use bicycle_protocol::{
    openai::{
        CompletionChoice, CompletionChunk, CompletionResponse, CompletionsRequest,
        FinishReason as OpenAiFinish, SSE_DONE, Stop, Usage,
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
    control::worker_link::Generation,
    conversations::store::MessageStatus,
    inference::chat::{self, PumpEvent, TurnRecorder},
    state::AppState,
};
/// `POST /v1/completions`: legacy text completion, non-streaming or SSE.
pub async fn completions(
    State(state): State<AppState>,
    OpenAiJson(req): OpenAiJson<CompletionsRequest>,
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
    let Some(prompt) = req.prompt.single() else {
        let message = if req.prompt.is_tokens() {
            "Token ID prompts are not supported; send text instead."
        } else {
            "Batch prompts (`prompt` arrays with more than one entry) are not supported."
        };
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            message,
            Some("prompt"),
            Some("unsupported_parameter"),
        );
    };
    if req.n.unwrap_or(1) > 1 {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "`n` greater than 1 is not supported.",
            Some("n"),
            Some("unsupported_parameter"),
        );
    }
    if req.best_of.is_some_and(|best_of| best_of > 1) {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "`best_of` greater than 1 is not supported.",
            Some("best_of"),
            Some("unsupported_parameter"),
        );
    }
    if req.echo == Some(true) {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "`echo` is not supported because prompts go through the chat template.",
            Some("echo"),
            Some("unsupported_parameter"),
        );
    }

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
    let include_usage = req.include_usage();
    let stop = req.stop.clone();
    let model = req.model.clone();
    let ttft = Duration::from_secs(state.config.api.ttft_timeout_secs);
    let token_timeout = Duration::from_secs(state.config.api.token_timeout_secs);

    let worker_request = GenerateRequest {
        session_id: session_id.clone(),
        model_id: model.clone(),
        messages: vec![ChatMessage {
            role: "user".into(),
            content: prompt.to_owned(),
        }],
        sampling: Some(SamplingParams {
            temperature: req
                .temperature
                .unwrap_or(state.config.api.sampling.temperature),
            top_p: req.top_p.unwrap_or(state.config.api.sampling.top_p),
            top_k: state.config.api.sampling.top_k,
            repeat_penalty: state.config.api.sampling.repeat_penalty,
            seed: req.seed.map_or(0, |seed| seed as u64),
            max_tokens: req
                .max_tokens
                .unwrap_or(state.config.api.default_max_tokens),
        }),
        grammar_gbnf: String::new(),
        chat_template_override: String::new(),
    };

    let mut recorder = TurnRecorder::new(
        state.sessions.clone(),
        session_id.clone(),
        model.clone(),
        String::new(),
        Some(prompt.to_owned()),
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

    let id = format!("cmpl_{}", generation.request_id);
    let created = bicycle_protocol::time::now_unix();
    if streaming {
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
    } else {
        match collect(generation, stop, ttft, token_timeout, &mut recorder).await {
            Ok(completion) => {
                let mut response = CompletionResponse::new(id, model, created);
                response.choices.push(CompletionChoice {
                    text: completion.text,
                    index: 0,
                    finish_reason: Some(completion.finish),
                    logprobs: None,
                });
                response.usage = Some(completion.usage);
                Json(response).into_response()
            }
            Err(response) => response,
        }
    }
}

/// Result of aggregating one worker generation.
struct Completion {
    text: String,
    usage: Usage,
    finish: OpenAiFinish,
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

    let finish_name = match finish {
        OpenAiFinish::Stop => "stop",
        OpenAiFinish::Length => "length",
        _ => "stop",
    };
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
        text,
        usage,
        finish,
    })
}

/// Forward worker tokens as legacy completion SSE chunks.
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
    let created = bicycle_protocol::time::now_unix();
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(32);

    tokio::spawn(async move {
        // Capture the guard so it lives exactly as long as this task.
        let _session_guard = session_guard;
        let mut generation = generation;
        let mut buffer = StopBuffer::new(stop.as_ref());
        let mut timeout = ttft;
        let mut emitted = String::new();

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
                                &CompletionChunk::text(&id, &model, created, text)
                                    .with_include_usage(include_usage),
                            )))
                            .await
                            .is_err()
                        {
                            recorder
                                .finish(&emitted, MessageStatus::Partial, "cancelled", None, None)
                                .await;
                            break;
                        }
                    }
                    if stopped {
                        // Usage is unknown when we cancel at a stop sequence.
                        recorder
                            .finish(&emitted, MessageStatus::Complete, "stop", None, None)
                            .await;
                        let _ = tx
                            .send(Ok(sse_json(
                                &CompletionChunk::finish(&id, &model, created, OpenAiFinish::Stop)
                                    .with_include_usage(include_usage),
                            )))
                            .await;
                        break;
                    }
                }
                PumpEvent::Finished { usage, finish } => {
                    let tail = buffer.flush();
                    if !tail.is_empty() {
                        emitted.push_str(&tail);
                        let _ = tx
                            .send(Ok(sse_json(
                                &CompletionChunk::text(&id, &model, created, tail)
                                    .with_include_usage(include_usage),
                            )))
                            .await;
                    }
                    finish_chunk(
                        &tx,
                        &id,
                        &model,
                        created,
                        finish,
                        &mut recorder,
                        &emitted,
                        Some(usage),
                    )
                    .await;
                    if include_usage {
                        let _ = tx
                            .send(Ok(sse_json(&CompletionChunk::usage(
                                &id, &model, created, usage,
                            ))))
                            .await;
                    }
                    break;
                }
                PumpEvent::Failed { message, .. } => {
                    fail_chunk(&mut recorder, &emitted, &message).await;
                    break;
                }
                PumpEvent::Timeout => {
                    fail_chunk(&mut recorder, &emitted, "worker_timeout").await;
                    break;
                }
                PumpEvent::Disconnected => {
                    fail_chunk(&mut recorder, &emitted, "worker_disconnected").await;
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

/// Emit the terminal chunk and record the turn.
#[allow(clippy::too_many_arguments)]
async fn finish_chunk(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    id: &str,
    model: &str,
    created: u64,
    finish: OpenAiFinish,
    recorder: &mut TurnRecorder,
    emitted: &str,
    usage: Option<Usage>,
) {
    let finish_name = match finish {
        OpenAiFinish::Stop => "stop",
        OpenAiFinish::Length => "length",
        _ => "stop",
    };
    recorder
        .finish(emitted, MessageStatus::Complete, finish_name, usage, None)
        .await;
    let _ = tx
        .send(Ok(sse_json(&CompletionChunk::finish(
            id, model, created, finish,
        ))))
        .await;
}

/// Record the failure; legacy streams just end (the error is in the logs).
async fn fail_chunk(recorder: &mut TurnRecorder, emitted: &str, record_error: &str) {
    recorder
        .finish(
            emitted,
            MessageStatus::Error,
            "error",
            None,
            Some(record_error),
        )
        .await;
}

fn sse_json<T: serde::Serialize>(value: &T) -> Event {
    Event::default().data(serde_json::to_string(value).expect("completion chunks serialize"))
}
