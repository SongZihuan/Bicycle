//! Native (non-OpenAI) text completion: `/completion`, `/completions`, `/infill`.

use std::{convert::Infallible, time::Duration, time::Instant};

use axum::{
    extract::State,
    http::StatusCode,
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use bicycle_protocol::{
    openai::{self, FinishReason as OpenAiFinish, Stop},
    v1::{ChatMessage, GenerateRequest, SamplingParams},
};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::{
    api::server::{
        LlamaJson, chat_error_native, chat_error_status, default_model_id, invalid_request,
        native_error, not_found, not_supported, unavailable,
    },
    config::UpstreamKind,
    inference::{chat, grammar, routing, upstream},
    state::AppState,
};

/// Jinja override that passes the user message content straight to the model
/// without chat-role framing or a generation prompt, so `/completion` and
/// `/infill` continue raw text like llama.cpp's native endpoint.
const RAW_PROMPT_TEMPLATE: &str = "{% for m in messages %}{{ m.content }}{% endfor %}";

/// `POST /completion` (and legacy native `POST /completions`).
pub async fn completion(
    State(state): State<AppState>,
    LlamaJson(body): LlamaJson<Value>,
) -> Response {
    run_native(&state, body).await
}

/// `POST /infill`: fill the middle between `input_prefix` and `input_suffix`.
pub async fn infill(State(state): State<AppState>, LlamaJson(body): LlamaJson<Value>) -> Response {
    let Some(prefix) = body.get("input_prefix").and_then(Value::as_str) else {
        return invalid_request("\"input_prefix\" is required");
    };
    let Some(suffix) = body.get("input_suffix").and_then(Value::as_str) else {
        return invalid_request("\"input_suffix\" is required");
    };
    let prompt = match body.get("prompt") {
        None | Some(Value::Null) => "",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => return invalid_request("\"prompt\" must be a string"),
    };
    let extra = match body.get("input_extra") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => {
            return invalid_request(
                "\"input_extra\" must be an array of {\"filename\": string, \"text\": string}",
            );
        }
    };
    for chunk in &extra {
        if !chunk.get("text").is_some_and(Value::is_string) {
            return invalid_request(
                "extra_context chunk must contain a \"text\" field with a string value",
            );
        }
        if let Some(file) = chunk.get("filename")
            && !file.is_string()
        {
            return invalid_request("extra_context chunk's \"filename\" field must be a string");
        }
    }

    let pre_tag = body
        .get("fim_prefix_token")
        .and_then(Value::as_str)
        .unwrap_or("<|fim_prefix|>");
    let suf_tag = body
        .get("fim_suffix_token")
        .and_then(Value::as_str)
        .unwrap_or("<|fim_suffix|>");
    let mid_tag = body
        .get("fim_middle_token")
        .and_then(Value::as_str)
        .unwrap_or("<|fim_middle|>");
    let spm_infill = body
        .get("spm_infill")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut fim = String::new();
    for chunk in &extra {
        let filename = chunk
            .get("filename")
            .and_then(Value::as_str)
            .unwrap_or("tmp");
        let text = chunk.get("text").and_then(Value::as_str).unwrap_or("");
        fim.push_str("<|fim_sep|>");
        fim.push_str(filename);
        fim.push('\n');
        fim.push_str(text);
    }
    if spm_infill {
        // Suffix-prefix-middle order when `spm_infill = true`.
        fim.push_str(suf_tag);
        fim.push_str(suffix);
        fim.push_str(pre_tag);
        fim.push_str(prefix);
        fim.push_str(prompt);
    } else {
        // PSM order (llama-server default `spm_infill = false`): <pre>prefix<prompt><suf>suffix<mid>
        fim.push_str(pre_tag);
        fim.push_str(prefix);
        fim.push_str(prompt);
        fim.push_str(suf_tag);
        fim.push_str(suffix);
    }
    fim.push_str(mid_tag);

    let mut merged = body.as_object().cloned().unwrap_or_default();
    merged.insert("prompt".to_owned(), Value::String(fim));
    run_native(&state, Value::Object(merged)).await
}

/// Root URL of an upstream with any trailing `/v1` removed (native routes are not under `/v1`).
fn native_root(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    base.strip_suffix("/v1").unwrap_or(base).to_owned()
}

struct NativeParams {
    model: String,
    temperature: f32,
    top_p: f32,
    top_k: u32,
    repeat_penalty: f32,
    seed: u64,
    max_tokens: u32,
    grammar_gbnf: String,
    stop: Option<Stop>,
    stream: bool,
    id_slot: i64,
    timings_per_token: bool,
    response_fields: Option<Vec<String>>,
    generation_settings: Value,
}

fn f32_field(body: &Value, key: &str, default: f32) -> f32 {
    body.get(key)
        .and_then(Value::as_f64)
        .map_or(default, |v| v as f32)
}

fn parse_params(state: &AppState, model: String, body: &Value) -> Result<NativeParams, Response> {
    let defaults = &state.config.api.sampling;
    let n_predict = body.get("n_predict").and_then(Value::as_i64).unwrap_or(-1);
    let max_tokens = if n_predict > 0 {
        u32::try_from(n_predict).unwrap_or(state.config.api.default_max_tokens)
    } else {
        body.get("max_tokens")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(state.config.api.default_max_tokens)
    };
    let seed = body
        .get("seed")
        .and_then(Value::as_i64)
        .filter(|s| *s >= 0)
        .map_or(0, |s| s as u64);
    let stop = match body.get("stop") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(Stop::String(s.clone())),
        Some(Value::String(_)) => None,
        Some(Value::Array(items)) => {
            let mut words = Vec::with_capacity(items.len());
            for item in items {
                let Some(word) = item.as_str() else {
                    return Err(invalid_request(
                        "\"stop\" must be a string or an array of strings",
                    ));
                };
                if !word.is_empty() {
                    words.push(word.to_owned());
                }
            }
            if words.is_empty() {
                None
            } else {
                Some(Stop::StringArray(words))
            }
        }
        Some(_) => {
            return Err(invalid_request(
                "\"stop\" must be a string or an array of strings",
            ));
        }
    };
    let grammar_gbnf = if let Some(g) = body.get("grammar").and_then(Value::as_str) {
        if !g.trim().is_empty() {
            g.to_owned()
        } else {
            String::new()
        }
    } else if let Some(schema) = body.get("json_schema") {
        let parsed = match schema {
            Value::Object(_) => Ok(schema.clone()),
            Value::String(text) => serde_json::from_str::<Value>(text)
                .map_err(|err| invalid_request(format!("invalid json_schema string: {err}"))),
            _ => Err(invalid_request("\"json_schema\" must be a JSON object")),
        }?;
        grammar::json_schema_grammar(&parsed)
            .map_err(|err| invalid_request(format!("invalid JSON schema: {err}")))?
    } else {
        String::new()
    };
    let id_slot = body
        .get("id_slot")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let timings_per_token = body
        .get("timings_per_token")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let response_fields = body
        .get("response_fields")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        });

    let generation_settings = json!({
        "temperature": body.get("temperature").cloned().unwrap_or(json!(defaults.temperature)),
        "top_k": body.get("top_k").cloned().unwrap_or(json!(defaults.top_k)),
        "top_p": body.get("top_p").cloned().unwrap_or(json!(defaults.top_p)),
        "repeat_penalty": body.get("repeat_penalty").cloned().unwrap_or(json!(defaults.repeat_penalty)),
        "seed": seed,
        "n_predict": if n_predict > 0 { n_predict } else { i64::from(max_tokens) },
        "stop": body.get("stop").cloned().unwrap_or_else(|| json!([])),
        "grammar": body.get("grammar").cloned().unwrap_or(Value::Null),
        "json_schema": body.get("json_schema").cloned().unwrap_or(Value::Null),
        "stream": body.get("stream").and_then(Value::as_bool).unwrap_or(false),
        "id_slot": id_slot,
    });

    Ok(NativeParams {
        model,
        temperature: f32_field(body, "temperature", defaults.temperature),
        top_p: f32_field(body, "top_p", defaults.top_p),
        top_k: body
            .get("top_k")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(defaults.top_k),
        repeat_penalty: f32_field(body, "repeat_penalty", defaults.repeat_penalty),
        seed,
        max_tokens,
        grammar_gbnf,
        stop,
        stream: body.get("stream").and_then(Value::as_bool).unwrap_or(false),
        id_slot,
        timings_per_token,
        response_fields,
        generation_settings,
    })
}

fn parse_prompts(value: Option<&Value>) -> Result<Vec<String>, Response> {
    match value {
        Some(Value::String(text)) if !text.is_empty() => Ok(vec![text.clone()]),
        Some(Value::String(_)) => Err(invalid_request("\"prompt\" cannot be empty")),
        Some(Value::Array(items)) => {
            if items.is_empty() {
                return Err(invalid_request("\"prompt\" must not be empty"));
            }
            if items.iter().all(Value::is_string) {
                return items
                    .iter()
                    .map(|item| {
                        let text = item.as_str().unwrap_or_default();
                        if text.is_empty() {
                            Err(invalid_request("prompt strings must not be empty"))
                        } else {
                            Ok(text.to_owned())
                        }
                    })
                    .collect();
            }
            if items.iter().all(|v| v.is_number() || v.is_array()) {
                return Err(invalid_request(
                    "Token ID prompts are not supported by Bicycle workers; send text instead.",
                ));
            }
            Err(invalid_request(
                "\"prompt\" must be a string or an array of strings",
            ))
        }
        _ => Err(invalid_request(
            "\"prompt\" is required and must be a string",
        )),
    }
}

async fn run_native(state: &AppState, body: Value) -> Response {
    if !body.is_object() {
        return invalid_request("Request body must be a JSON object");
    }
    let prompts = match parse_prompts(body.get("prompt")) {
        Ok(prompts) => prompts,
        Err(response) => return response,
    };
    let requested = body.get("model").and_then(Value::as_str).unwrap_or("");
    let model = if requested == routing::AUTO_MODEL {
        match routing::resolve(&state.inference(), &prompts.join("\n"), requested).await {
            Ok(Some(decision)) => {
                tracing::info!(
                    target: "bicycle::routing",
                    intent = %decision.intent,
                    model = %decision.model,
                    "native routed request"
                );
                decision.model
            }
            Ok(None) => return invalid_request("model \"auto\" did not resolve to a model"),
            Err(err) => return invalid_request(err.to_string()),
        }
    } else {
        match default_model_id(state, body.get("model").and_then(Value::as_str)).await {
            Some(model) => model,
            None => return unavailable("No model is loaded and none was specified in the request"),
        }
    };
    let params = match parse_params(state, model.clone(), &body) {
        Ok(params) => params,
        Err(response) => return response,
    };

    let target = upstream::resolve_target(&state.config.upstreams, &state.repo, &model);
    match target {
        upstream::ModelTarget::Upstream(provider) => {
            native_upstream_relay(provider, &model, &body, &prompts, params.stream).await
        }
        upstream::ModelTarget::Unknown => not_found(format!("model '{model}' not found")),
        upstream::ModelTarget::Local { fallback } => {
            local_native(state, params, prompts, body, fallback).await
        }
    }
}

async fn native_upstream_relay(
    provider: &crate::config::UpstreamProvider,
    public_model: &str,
    body: &Value,
    prompts: &[String],
    stream: bool,
) -> Response {
    if provider.kind != UpstreamKind::OpenAi {
        return not_supported(
            "Native /completion relay is only supported for OpenAI-compatible upstreams; use /v1/chat/completions for Anthropic models.",
        );
    }
    let upstream_model = provider.upstream_model(public_model);
    let root = native_root(&provider.base_url);
    if prompts.len() == 1 {
        let mut fwd = body.clone();
        fwd["model"] = json!(upstream_model);
        if stream {
            fwd["stream"] = json!(true);
        }
        return upstream::native_post(provider, format!("{root}/completion"), fwd).await;
    }

    let url = format!("{root}/completion");
    if stream {
        // Multi-prompt native stream: concatenate upstream native SSE streams
        // sequentially in prompt order (upstream tags each single-prompt call).
        let mut requests = Vec::with_capacity(prompts.len());
        for prompt in prompts {
            let mut fwd = body.clone();
            fwd["model"] = json!(upstream_model);
            fwd["prompt"] = json!(prompt);
            fwd["stream"] = json!(true);
            requests.push((prompt.clone(), fwd));
        }
        let (tx, rx) = mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(32);
        let provider = provider.clone();
        tokio::spawn(async move {
            use tokio_stream::StreamExt;

            for (_prompt, fwd) in requests {
                let response = upstream::native_post(&provider, url.clone(), fwd).await;
                let mut stream = response.into_body().into_data_stream();
                while let Some(item) = stream.next().await {
                    let bytes = match item {
                        Ok(bytes) => bytes,
                        Err(err) => {
                            let _ = tx.send(Err(std::io::Error::other(err))).await;
                            return;
                        }
                    };
                    if tx.send(Ok(bytes)).await.is_err() {
                        return;
                    }
                }
            }
        });
        return (
            [
                (axum::http::header::CONTENT_TYPE, "text/event-stream"),
                (axum::http::header::CACHE_CONTROL, "no-cache"),
            ],
            axum::body::Body::from_stream(ReceiverStream::new(rx)),
        )
            .into_response();
    }

    // Batch prompts: llama-server's non-OAI /completion accepts one prompt string
    // per native call and returns an array of results.
    let mut results = Vec::with_capacity(prompts.len());
    for (index, prompt) in prompts.iter().enumerate() {
        let mut fwd = body.clone();
        fwd["model"] = json!(upstream_model);
        fwd["prompt"] = json!(prompt);
        fwd["stream"] = json!(false);
        let response = upstream::native_post(provider, url.clone(), fwd).await;
        match collect_json(response).await {
            Ok(mut value) => {
                if let Some(obj) = value.as_object_mut() {
                    obj.insert("index".to_owned(), json!(index));
                }
                results.push(value);
            }
            Err(response) => return response,
        }
    }
    axum::Json(Value::Array(results)).into_response()
}

async fn collect_json(response: Response) -> Result<Value, Response> {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 32 * 1024 * 1024)
        .await
        .map_err(|err| native_error(StatusCode::BAD_GATEWAY, "server_error", err.to_string()))?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|err| native_error(StatusCode::BAD_GATEWAY, "server_error", err.to_string()))?;
    if !status.is_success() {
        let message = value
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("upstream completion failed");
        return Err(native_error(status, "server_error", message));
    }
    Ok(value)
}

async fn local_native(
    state: &AppState,
    params: NativeParams,
    prompts: Vec<String>,
    body: Value,
    fallback: Option<&crate::config::UpstreamProvider>,
) -> Response {
    if !params.stream {
        let mut results = Vec::with_capacity(prompts.len());
        for (index, prompt) in prompts.iter().enumerate() {
            match run_one_prompt(state, &params, prompt, index).await {
                Ok(value) => results.push(value),
                Err(err) => {
                    if let Some(provider) = fallback
                        && upstream::can_fallback_to_upstream(&err)
                    {
                        return native_upstream_relay(
                            provider,
                            &params.model,
                            &body,
                            &prompts,
                            params.stream,
                        )
                        .await;
                    }
                    return chat_error_native(err);
                }
            }
        }
        let value = if results.len() == 1 {
            results.pop().unwrap_or(Value::Null)
        } else {
            Value::Array(results)
        };
        return axum::Json(value).into_response();
    }

    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(32);
    let state = state.clone();
    tokio::spawn(async move {
        for (index, prompt) in prompts.iter().enumerate() {
            if let Err(err) = state_stream_one(&state, &params, prompt, index, &tx).await {
                let (status, kind) = chat_error_status(&err);
                let payload = json!({
                    "error": {
                        "code": status.as_u16(),
                        "message": err.to_string(),
                        "type": kind,
                    }
                });
                let _ = tx
                    .send(Ok(Event::default().data(payload.to_string())))
                    .await;
                break;
            }
        }
    });
    Sse::new(ReceiverStream::new(rx))
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("ping"),
        )
        .into_response()
}

async fn run_one_prompt(
    state: &AppState,
    params: &NativeParams,
    prompt: &str,
    index: usize,
) -> Result<Value, chat::ChatError> {
    // Sharing a stable per-slot session id lets workers reuse cached prompt
    // prefixes; workers key KV reuse on (session, model) plus token-prefix match.
    let session_id = format!("native-completion-{index}");
    let request = build_worker_request(&params.model, &session_id, prompt, params);
    let started_at = Instant::now();
    let dispatched = chat::dispatch_chat(&state.inference(), &session_id, &request).await?;
    let mut generation = dispatched.generation;
    let ttft = Duration::from_secs(state.config.api.ttft_timeout_secs);
    let token_timeout = Duration::from_secs(state.config.api.token_timeout_secs);

    let mut timeout = ttft;
    let mut text = String::new();
    let mut prompt_tokens = 0u32;
    let mut prompt_ms = 0f64;
    let mut decode_started: Option<Instant> = None;

    let (usage, finish) = loop {
        match chat::next_event(&mut generation, timeout).await {
            chat::PumpEvent::Started { prompt_tokens: pt } => {
                timeout = token_timeout;
                prompt_tokens = pt;
                prompt_ms = started_at.elapsed().as_secs_f64() * 1e3;
                decode_started = Some(Instant::now());
            }
            chat::PumpEvent::Token(token) => {
                timeout = token_timeout;
                text.push_str(&token);
            }
            chat::PumpEvent::Finished { usage, finish } => break (usage, finish),
            chat::PumpEvent::Failed { code, message } => {
                return Err(chat::ChatError::Worker { code, message });
            }
            chat::PumpEvent::Timeout => return Err(chat::ChatError::Timeout),
            chat::PumpEvent::Disconnected => return Err(chat::ChatError::Disconnected),
        }
    };

    let mut stopping_word = String::new();
    let mut final_finish = finish;
    if let Some(stop) = &params.stop
        && let Some(index) = openai::stop_find(stop, &text)
    {
        stopping_word = openai::stop_matched(stop, &text).unwrap_or_default();
        text.truncate(index);
        final_finish = OpenAiFinish::Stop;
    }

    let decode_ms = decode_started.map_or_else(
        || (started_at.elapsed().as_secs_f64() * 1e3 - prompt_ms).max(0.0),
        |t| t.elapsed().as_secs_f64() * 1e3,
    );

    let mut value = json!({
        "index": index,
        "content": text,
        "tokens": [],
        "id_slot": params.id_slot,
        "stop": true,
        "model": params.model,
        "tokens_predicted": usage.completion_tokens,
        "tokens_evaluated": prompt_tokens,
        "generation_settings": params.generation_settings,
        "prompt": prompt,
        "has_new_line": prompt.ends_with('\n'),
        "truncated": false,
        "stop_type": stop_type_name(&stopping_word, final_finish),
        "stopping_word": stopping_word,
        "tokens_cached": 0,
        "timings": timings_json(prompt_tokens, usage.completion_tokens, prompt_ms, decode_ms),
    });
    apply_response_fields(&mut value, params.response_fields.as_deref());
    Ok(value)
}

async fn state_stream_one(
    state: &AppState,
    params: &NativeParams,
    prompt: &str,
    index: usize,
    tx: &mpsc::Sender<Result<Event, Infallible>>,
) -> Result<(), chat::ChatError> {
    let session_id = format!("native-completion-{index}");
    let request = build_worker_request(&params.model, &session_id, prompt, params);
    let dispatched = chat::dispatch_chat(&state.inference(), &session_id, &request).await?;
    let mut generation = dispatched.generation;
    let ttft = Duration::from_secs(state.config.api.ttft_timeout_secs);
    let token_timeout = Duration::from_secs(state.config.api.token_timeout_secs);

    let mut timeout = ttft;
    let mut buffer = crate::api::sse::StopBuffer::new(params.stop.as_ref());
    let mut prompt_tokens = 0u32;
    let mut predicted = 0u32;
    let mut prompt_ms = 0f64;
    let started_at = Instant::now();
    let mut decode_started: Option<Instant> = None;

    loop {
        match chat::next_event(&mut generation, timeout).await {
            chat::PumpEvent::Started { prompt_tokens: pt } => {
                timeout = token_timeout;
                prompt_tokens = pt;
                prompt_ms = started_at.elapsed().as_secs_f64() * 1e3;
                decode_started = Some(Instant::now());
            }
            chat::PumpEvent::Token(piece) => {
                timeout = token_timeout;
                predicted = predicted.saturating_add(1);
                let (text, stopped) = buffer.push(&piece);
                if !text.is_empty() {
                    let mut chunk = json!({
                        "index": index,
                        "content": text,
                        "tokens": [],
                        "stop": false,
                        "id_slot": params.id_slot,
                        "tokens_predicted": predicted,
                        "tokens_evaluated": prompt_tokens,
                    });
                    if params.timings_per_token {
                        let decode_ms =
                            decode_started.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1e3);
                        chunk["timings"] =
                            timings_json(prompt_tokens, predicted, prompt_ms, decode_ms);
                    }
                    if tx
                        .send(Ok(Event::default().data(chunk.to_string())))
                        .await
                        .is_err()
                    {
                        // Client disconnected: dropping `generation` cancels on the worker.
                        return Ok(());
                    }
                }
                if stopped {
                    let stopping_word = buffer.matched().unwrap_or("").to_owned();
                    let decode_ms = decode_started.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1e3);
                    let mut final_chunk = json!({
                        "index": index,
                        "content": "",
                        "tokens": [],
                        "stop": true,
                        "id_slot": params.id_slot,
                        "model": params.model,
                        "tokens_predicted": predicted,
                        "tokens_evaluated": prompt_tokens,
                        "stop_type": "word",
                        "stopping_word": stopping_word,
                        "timings": timings_json(prompt_tokens, predicted, prompt_ms, decode_ms),
                    });
                    apply_response_fields(&mut final_chunk, params.response_fields.as_deref());
                    let _ = tx
                        .send(Ok(Event::default().data(final_chunk.to_string())))
                        .await;
                    return Ok(());
                }
            }
            chat::PumpEvent::Finished { usage, finish } => {
                let tail = buffer.flush();
                let decode_ms = decode_started.map_or_else(
                    || (started_at.elapsed().as_secs_f64() * 1e3 - prompt_ms).max(0.0),
                    |t| t.elapsed().as_secs_f64() * 1e3,
                );
                let stop_type = if finish == OpenAiFinish::Length {
                    "limit"
                } else {
                    "eos"
                };
                let mut final_chunk = json!({
                    "index": index,
                    "content": tail,
                    "tokens": [],
                    "stop": true,
                    "id_slot": params.id_slot,
                    "model": params.model,
                    "tokens_predicted": usage.completion_tokens,
                    "tokens_evaluated": prompt_tokens,
                    "generation_settings": params.generation_settings,
                    "prompt": prompt,
                    "stop_type": stop_type,
                    "stopping_word": "",
                    "timings": timings_json(prompt_tokens, usage.completion_tokens, prompt_ms, decode_ms),
                });
                apply_response_fields(&mut final_chunk, params.response_fields.as_deref());
                let _ = tx
                    .send(Ok(Event::default().data(final_chunk.to_string())))
                    .await;
                return Ok(());
            }
            chat::PumpEvent::Failed { code, message } => {
                return Err(chat::ChatError::Worker { code, message });
            }
            chat::PumpEvent::Timeout => return Err(chat::ChatError::Timeout),
            chat::PumpEvent::Disconnected => return Err(chat::ChatError::Disconnected),
        }
    }
}

fn build_worker_request(
    model: &str,
    session_id: &str,
    prompt: &str,
    params: &NativeParams,
) -> GenerateRequest {
    GenerateRequest {
        session_id: session_id.to_owned(),
        model_id: model.to_owned(),
        messages: vec![ChatMessage {
            role: "user".into(),
            content: prompt.to_owned(),
        }],
        sampling: Some(SamplingParams {
            temperature: params.temperature,
            top_p: params.top_p,
            top_k: params.top_k,
            repeat_penalty: params.repeat_penalty,
            seed: params.seed,
            max_tokens: params.max_tokens,
        }),
        grammar_gbnf: params.grammar_gbnf.clone(),
        chat_template_override: RAW_PROMPT_TEMPLATE.to_owned(),
    }
}

fn stop_type_name(stopping_word: &str, finish: OpenAiFinish) -> &'static str {
    if !stopping_word.is_empty() {
        "word"
    } else if finish == OpenAiFinish::Length {
        "limit"
    } else if finish == OpenAiFinish::Stop {
        "eos"
    } else {
        "none"
    }
}

fn timings_json(prompt_n: u32, predicted_n: u32, prompt_ms: f64, decode_ms: f64) -> Value {
    let prompt_ms = prompt_ms.max(0.0);
    let decode_ms = decode_ms.max(0.0);
    let prompt_per_token_ms = if prompt_n > 0 {
        prompt_ms / f64::from(prompt_n)
    } else {
        0.0
    };
    let predicted_per_token_ms = if predicted_n > 0 {
        decode_ms / f64::from(predicted_n)
    } else {
        0.0
    };
    let prompt_per_second = if prompt_ms > 0.0 {
        f64::from(prompt_n) * 1000.0 / prompt_ms
    } else {
        0.0
    };
    let predicted_per_second = if decode_ms > 0.0 {
        f64::from(predicted_n) * 1000.0 / decode_ms
    } else {
        0.0
    };
    json!({
        "cache_n": 0,
        "prompt_n": prompt_n,
        "prompt_ms": prompt_ms,
        "prompt_per_token_ms": prompt_per_token_ms,
        "prompt_per_second": prompt_per_second,
        "predicted_n": predicted_n,
        "predicted_ms": decode_ms,
        "predicted_per_token_ms": predicted_per_token_ms,
        "predicted_per_second": predicted_per_second,
    })
}

/// llama-server `response_fields` filter: empty list keeps everything; nested
/// object paths separated by `/` are keyed by their full slash-separated path
/// (matching `json_get_nested_values`, e.g. `"generation_settings/n_predict"`).
fn apply_response_fields(value: &mut Value, fields: Option<&[String]>) {
    let Some(fields) = fields.filter(|fields| !fields.is_empty()) else {
        return;
    };
    let mut filtered = Map::new();
    for path in fields {
        let mut current: &Value = value;
        let mut found = true;
        for segment in path.split('/') {
            if let Some(next) = current.get(segment) {
                current = next;
            } else {
                found = false;
                break;
            }
        }
        if found {
            filtered.insert(path.clone(), current.clone());
        }
    }
    *value = Value::Object(filtered);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn render_raw(prompt: &str) -> String {
        let mut env = minijinja::Environment::new();
        env.add_template("chat", RAW_PROMPT_TEMPLATE).unwrap();
        let tmpl = env.get_template("chat").unwrap();
        let messages = minijinja::Value::from(minijinja::value::Serde(
            &json!([{"role": "user", "content": prompt}]),
        ));
        tmpl.render(minijinja::context! { messages => messages })
            .unwrap()
    }

    #[test]
    fn raw_prompt_template_emits_exact_prompt_without_chat_framing() {
        let prompt = "def fib(n):\n    ";
        assert_eq!(render_raw(prompt), prompt);
    }

    #[test]
    fn prompt_parsing_accepts_strings_and_rejects_token_ids() {
        assert_eq!(parse_prompts(Some(&json!("abc"))).unwrap(), vec!["abc"]);
        assert_eq!(
            parse_prompts(Some(&json!(["a", "b"]))).unwrap(),
            vec!["a".to_owned(), "b".to_owned()]
        );
        assert!(parse_prompts(Some(&json!([1, 2, 3]))).is_err());
        assert!(parse_prompts(Some(&json!([]))).is_err());
        assert!(parse_prompts(None).is_err());
    }

    #[test]
    fn timings_and_response_fields_match_llama_shape() {
        let t = timings_json(10, 20, 50.0, 100.0);
        assert_eq!(t["prompt_per_second"], json!(200.0));
        assert_eq!(t["predicted_per_second"], json!(200.0));

        let mut val =
            json!({"content": "hi", "stop": true, "generation_settings": {"n_predict": 8}});
        apply_response_fields(&mut val, Some(&[]));
        assert!(
            val.get("generation_settings").is_some(),
            "empty list disables filter"
        );

        let mut val =
            json!({"content": "hi", "stop": true, "generation_settings": {"n_predict": 8}});
        apply_response_fields(
            &mut val,
            Some(&[
                "content".to_owned(),
                "generation_settings/n_predict".to_owned(),
                "missing/nested".to_owned(),
            ]),
        );
        assert_eq!(
            val,
            json!({"content": "hi", "generation_settings/n_predict": 8})
        );
    }
}
