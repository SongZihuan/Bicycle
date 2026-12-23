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
        CreateCompletionRequest, FinishReason as OpenAiFinish, SSE_DONE, Stop, Usage,
        completion_choice, completion_chunk_finish, completion_chunk_text, completion_chunk_usage,
        completion_include_usage, completion_is_streaming, completion_response, finish_reason_name,
        prompt_is_tokens, prompt_single,
    },
    v1::{ChatMessage, GenerateRequest, SamplingParams},
};
use tokio::sync::{OwnedMutexGuard, mpsc};
use tokio_stream::wrappers::ReceiverStream;

use crate::{
    api::{
        OpenAiJson,
        errors::{aggregate_error_response, chat_error_response, openai_error},
        sse::{StopBuffer, sse_json},
    },
    control::nodes::worker_link::Generation,
    conversations::store::MessageStatus,
    inference::chat::{self, PumpEvent, TurnRecorder},
    inference::upstream,
    state::AppState,
};
/// `POST /v1/completions`: legacy text completion, non-streaming or SSE.
pub async fn completions(
    State(state): State<AppState>,
    OpenAiJson(req): OpenAiJson<CreateCompletionRequest>,
) -> Response {
    let fallback = match upstream::resolve_target(&state.config.upstreams, &state.repo, &req.model)
    {
        upstream::ModelTarget::Upstream(provider) => {
            let upstream_model = provider.upstream_model(&req.model);
            return upstream::completions(
                provider,
                &req,
                &upstream_model,
                &req.model,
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
    let Some(prompt) = prompt_single(&req.prompt) else {
        let message = if prompt_is_tokens(&req.prompt) {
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

    // `user` pins a persisted session; unkeyed requests are stateless.
    let affinity = req.user.clone();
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

    let streaming = completion_is_streaming(&req);
    let include_usage = completion_include_usage(&req);
    let stop = req.stop.clone();
    let model = req.model.clone();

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

    let recorder_user_text = Some(prompt.to_owned());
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

    let dispatched =
        match chat::dispatch_chat(&state.inference(), &session_id, &worker_request).await {
            Ok(dispatched) => dispatched,
            Err(err) => {
                if let Some(provider) = fallback
                    && upstream::can_fallback_to_upstream(&err)
                {
                    drop(recorder);
                    let upstream_model = provider.upstream_model(&req.model);
                    return upstream::completions(
                        provider,
                        &req,
                        &upstream_model,
                        &req.model,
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
                let mut response = completion_response(&id, &model, created);
                response.choices.push(completion_choice(
                    completion.text,
                    0,
                    Some(completion.finish),
                ));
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
    match chat::aggregate(&mut generation, stop.as_ref(), ttft, token_timeout).await {
        Ok(done) => {
            let finish_name = finish_reason_name(done.finish);
            recorder
                .finish(
                    &done.text,
                    MessageStatus::Complete,
                    finish_name,
                    done.usage.clone(),
                    None,
                )
                .await;
            Ok(Completion {
                text: done.text,
                usage: done.usage.unwrap_or_default(),
                finish: done.finish,
            })
        }
        Err(err) => {
            recorder.record_aggregate_error(&err).await;
            Err(aggregate_error_response(&err))
        }
    }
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
                            .send(Ok(sse_json(&completion_chunk_text(
                                &id, &model, created, text,
                            ))))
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
                            .send(Ok(sse_json(&completion_chunk_finish(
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
                    let tail = buffer.flush();
                    if !tail.is_empty() {
                        emitted.push_str(&tail);
                        let _ = tx
                            .send(Ok(sse_json(&completion_chunk_text(
                                &id, &model, created, tail,
                            ))))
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
                        Some(usage.clone()),
                    )
                    .await;
                    if include_usage {
                        let _ = tx
                            .send(Ok(sse_json(&completion_chunk_usage(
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
    let finish_name = finish_reason_name(finish);
    recorder
        .finish(emitted, MessageStatus::Complete, finish_name, usage, None)
        .await;
    let _ = tx
        .send(Ok(sse_json(&completion_chunk_finish(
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
