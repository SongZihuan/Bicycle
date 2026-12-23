//! Server introspection and model-router control endpoints: `/health`, `/props`,
//! `/slots`, `/metrics`, `/lora-adapters`, `/v1/chat/completions/control`.

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::header,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    api::server::{LlamaJson, invalid_request, not_supported, unavailable},
    inference::metrics,
    state::AppState,
};

#[derive(Debug, Default, Deserialize)]
pub struct ModelQuery {
    model: Option<String>,
}

/// `GET /health` and `GET /v1/health` — public (no API key), matching llama-server.
pub async fn health() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

/// `GET /props`: active model metadata and default generation settings.
pub async fn get_props(State(state): State<AppState>, Query(query): Query<ModelQuery>) -> Response {
    let statuses = state.workers.list().await;
    let running_status = match query.model.as_deref().filter(|m| !m.trim().is_empty()) {
        Some(wanted) => statuses
            .iter()
            .find(|s| s.active_model == wanted || s.installed_models.iter().any(|m| m == wanted)),
        None => statuses.iter().find(|s| !s.active_model.is_empty()),
    };
    let model_id = query
        .model
        .clone()
        .filter(|m| !m.trim().is_empty())
        .or_else(|| {
            running_status
                .map(|s| s.active_model.clone())
                .filter(|m| !m.is_empty())
        })
        .or_else(|| {
            state
                .repo
                .list_by_type(bicycle_protocol::manifest::ModelType::Chat)
                .first()
                .map(|m| m.id.clone())
        });

    let manifest = model_id.as_deref().and_then(|id| state.repo.get(id));
    let default_sampling = match &running_status {
        Some(status) => state
            .workers
            .default_sampling(&status.device_id)
            .await
            .unwrap_or_else(|| default_sampling_params(&state)),
        None => default_sampling_params(&state),
    };

    let n_ctx = running_status
        .map(|s| s.n_ctx)
        .filter(|n| *n > 0)
        .or_else(|| {
            manifest
                .as_ref()
                .map(|m| m.n_ctx_default.unwrap_or(m.n_ctx_max))
        })
        .unwrap_or(state.config.worker.default_ctx);

    let total_slots = statuses
        .iter()
        .filter(|s| !s.active_model.is_empty())
        .count()
        .max(1);

    let model_path = manifest
        .as_ref()
        .and_then(|m| state.repo.resolve_file(&m.id, &m.file).ok())
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| model_id.clone())
        .unwrap_or_default();

    let model_name = model_id.unwrap_or_default();
    let has_vision = manifest.as_ref().is_some_and(|m| m.mmproj.is_some());
    let model_ftype = manifest
        .as_ref()
        .and_then(|m| m.quant.clone())
        .unwrap_or_else(|| "unknown".to_owned());
    let chat_template = manifest
        .as_ref()
        .and_then(|m| m.chat_template.clone())
        .unwrap_or_default();
    let is_sleeping = running_status.is_none();

    let params = json!({
        "seed": default_sampling.seed,
        "temperature": default_sampling.temperature,
        "dynatemp_range": 0.0,
        "top_k": default_sampling.top_k,
        "top_p": default_sampling.top_p,
        "min_p": 0.05,
        "repeat_penalty": default_sampling.repeat_penalty,
        "repeat_last_n": 64,
        "n_predict": default_sampling.max_tokens,
        "max_tokens": default_sampling.max_tokens,
        "stop": [],
        "stream": false,
        "grammar": "",
        "cache_prompt": true,
        "n_keep": 0,
    });

    Json(json!({
        "default_generation_settings": {
            "params": params,
            "n_ctx": n_ctx,
        },
        "total_slots": total_slots,
        "model_alias": model_name,
        "model_ftype": model_ftype,
        "model_path": model_path,
        "modalities": {
            "vision": has_vision,
            "video": false,
            "audio": false,
        },
        "endpoint_slots": true,
        "endpoint_props": true,
        "endpoint_metrics": true,
        "ui": false,
        "ui_settings": {},
        "chat_template": chat_template,
        "chat_template_caps": {},
        "build_info": format!("bicycle-router {}", env!("CARGO_PKG_VERSION")),
        "is_sleeping": is_sleeping,
        "cors_proxy_enabled": false,
    }))
    .into_response()
}

fn default_sampling_params(state: &AppState) -> bicycle_protocol::v1::SamplingParams {
    let s = &state.config.api.sampling;
    bicycle_protocol::v1::SamplingParams {
        temperature: s.temperature,
        top_p: s.top_p,
        top_k: s.top_k,
        repeat_penalty: s.repeat_penalty,
        seed: 0,
        max_tokens: state.config.api.default_max_tokens,
    }
}

/// `POST /props`: llama-server acknowledges without mutating global settings.
pub async fn post_props() -> Json<Value> {
    Json(json!({ "success": true }))
}

/// `GET /slots`: one slot entry per loaded worker model.
pub async fn get_slots(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let statuses = state.workers.list().await;
    let model_filter = query
        .get("model")
        .map(String::as_str)
        .filter(|s| !s.is_empty());

    let mut inflight_by_device = HashMap::new();
    {
        let scheduler = state.scheduler.lock().await;
        for worker in scheduler.workers() {
            inflight_by_device.insert(
                worker.device_id.clone(),
                worker.inflight.load(Ordering::Relaxed),
            );
        }
    }

    let mut slots = Vec::new();
    let mut next_id = 0u64;
    for status in &statuses {
        if status.active_model.is_empty() {
            continue;
        }
        if let Some(model) = model_filter
            && status.active_model != model
        {
            continue;
        }
        let inflight = inflight_by_device
            .get(&status.device_id)
            .copied()
            .unwrap_or(0);
        let sampling = state
            .workers
            .default_sampling(&status.device_id)
            .await
            .unwrap_or_else(|| default_sampling_params(&state));
        slots.push(json!({
            "id": next_id,
            "id_task": 0,
            "n_ctx": status.n_ctx,
            "model": status.active_model,
            "device_id": status.device_id,
            "is_processing": inflight > 0 || status.queue_depth > 0,
            "prompt": "",
            "next_token": [],
            "n_remaining": -1,
            "n_decoded": 0,
            "params": {
                "temperature": sampling.temperature,
                "top_p": sampling.top_p,
                "top_k": sampling.top_k,
                "repeat_penalty": sampling.repeat_penalty,
                "n_predict": sampling.max_tokens,
            },
        }));
        next_id += 1;
    }

    let fail_on_no_slot = query
        .get("fail_on_no_slot")
        .is_some_and(|value| !value.is_empty());
    if fail_on_no_slot && slots.is_empty() {
        return unavailable("no slot available");
    }
    Json(Value::Array(slots)).into_response()
}

/// `POST /slots/{id_slot}?action=save|restore|erase`.
pub async fn post_slot_action(
    Path(id_slot): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if id_slot.parse::<i64>().is_err() {
        return invalid_request("Invalid slot ID");
    }
    let action = query.get("action").map(String::as_str).unwrap_or("");
    if !matches!(action, "save" | "restore" | "erase") {
        return invalid_request("Invalid action");
    }
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if !parsed.get("filename").is_some_and(Value::is_string) {
        return invalid_request("\"filename\" is required and must be a string");
    }
    not_supported(
        "This server does not support slots action: KV cache file persistence is not exposed by Bicycle workers",
    )
}

/// `GET /metrics`: Prometheus text exposition with llama-server `llamacpp:*` names.
pub async fn get_metrics(
    State(state): State<AppState>,
    Query(query): Query<ModelQuery>,
) -> Response {
    let snap = metrics::snapshot();
    let statuses = state.workers.list().await;
    let model_filter = query.model.as_deref().filter(|m| !m.trim().is_empty());

    let mut requests_processing = 0u64;
    let mut requests_deferred = 0u64;
    let mut busy_tps_sum = 0f64;
    let mut busy_count = 0u64;
    {
        let scheduler = state.scheduler.lock().await;
        for status in &statuses {
            if let Some(model) = model_filter
                && status.active_model != model
            {
                continue;
            }
            requests_deferred += u64::from(status.queue_depth);
            if let Some(worker) = scheduler.worker(&status.device_id) {
                let inflight = u64::from(worker.inflight.load(Ordering::Relaxed));
                requests_processing += inflight;
                if inflight > 0 {
                    busy_tps_sum += f64::from(status.tokens_per_sec);
                    busy_count += 1;
                }
            }
        }
    }

    let prompt_tps = if snap.prompt_seconds_total > 0.0 {
        snap.prompt_tokens_total as f64 / snap.prompt_seconds_total
    } else {
        0.0
    };
    let predicted_tps = if busy_count > 0 {
        busy_tps_sum / busy_count as f64
    } else {
        0.0
    };

    let counters = [
        (
            "prompt_tokens_total",
            "Number of prompt tokens processed, excluding cached tokens",
            snap.prompt_tokens_total as f64,
        ),
        (
            "prompt_tokens_cached_total",
            "Number of prompt tokens reused from the cache",
            0.0,
        ),
        (
            "prompt_seconds_total",
            "Total time spent processing prompts",
            snap.prompt_seconds_total,
        ),
        (
            "tokens_predicted_total",
            "Number of generation tokens processed",
            snap.tokens_predicted_total as f64,
        ),
        (
            "tokens_predicted_seconds_total",
            "Total time spent generating tokens",
            snap.tokens_predicted_seconds_total,
        ),
        (
            "n_decode_total",
            "Total number of decode batches run",
            snap.n_decode_total as f64,
        ),
        (
            "n_tokens_max",
            "Largest observed sequence length (prompt + generation)",
            snap.n_tokens_max as f64,
        ),
        (
            "spec_decode_num_draft_tokens_total",
            "Speculative: Total draft tokens generated",
            0.0,
        ),
        (
            "spec_decode_num_accepted_tokens_total",
            "Speculative: Total draft tokens accepted by the target model",
            0.0,
        ),
        (
            "spec_decode_num_drafts_total",
            "Speculative: Total speculative decoding verification steps",
            0.0,
        ),
    ];
    let gauges = [
        (
            "prompt_tokens_seconds",
            "Average prompt throughput in tokens/s",
            prompt_tps,
        ),
        (
            "predicted_tokens_seconds",
            "Average generation throughput in tokens/s",
            predicted_tps,
        ),
        (
            "requests_processing",
            "Number of requests processing",
            requests_processing as f64,
        ),
        (
            "requests_deferred",
            "Number of requests deferred",
            requests_deferred as f64,
        ),
        (
            "n_busy_slots_per_decode",
            "Average number of busy slots per decode batch",
            requests_processing as f64,
        ),
    ];

    let mut body = String::with_capacity(2048);
    for (name, help, value) in counters {
        body.push_str(&format!("# HELP llamacpp:{name} {help}\n# TYPE llamacpp:{name} counter\nllamacpp:{name} {value}\n"));
    }
    for (name, help, value) in gauges {
        body.push_str(&format!(
            "# HELP llamacpp:{name} {help}\n# TYPE llamacpp:{name} gauge\nllamacpp:{name} {value}\n"
        ));
    }

    match axum::response::Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/plain; version=0.0.4")
        .header(
            "process-start-time-unix",
            metrics::process_start_unix().to_string(),
        )
        .body(axum::body::Body::from(body))
    {
        Ok(response) => response,
        Err(err) => unavailable(format!("metrics response build failed: {err}")),
    }
}

/// `GET /lora-adapters`: Bicycle workers expose no LoRA adapters -> empty list.
pub async fn get_lora_adapters() -> Json<Value> {
    Json(json!([]))
}

/// `POST /lora-adapters`: validate array shape then report unsupported hotswap.
pub async fn post_lora_adapters(LlamaJson(body): LlamaJson<Value>) -> Response {
    if !body.is_array() {
        return invalid_request("Request body must be an array");
    }
    not_supported("LoRA adapter hot-swap is not supported by Bicycle workers")
}

/// `POST /v1/chat/completions/control`: llama-server control contract.
///
/// Bicycle workers do not arm a reasoning-budget sampler, so `reasoning_end`
/// returns the exact llama.cpp runtime result for unarmed completions.
pub async fn chat_completions_control(LlamaJson(body): LlamaJson<Value>) -> Response {
    let id = body.get("id").and_then(Value::as_str).unwrap_or("");
    if id.is_empty() {
        return invalid_request("missing completion id");
    }
    let action = body.get("action").and_then(Value::as_str).unwrap_or("");
    if action != "reasoning_end" {
        return invalid_request("unknown control action");
    }
    Json(json!({
        "success": false,
        "message": "reasoning control not enabled for this completion",
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn health_reports_ok() {
        assert_eq!(health().await.0, json!({"status": "ok"}));
    }

    #[tokio::test]
    async fn control_validates_id_and_action() {
        let response =
            chat_completions_control(LlamaJson(json!({"action": "reasoning_end"}))).await;
        assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
        let response =
            chat_completions_control(LlamaJson(json!({"id": "x", "action": "bogus"}))).await;
        assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
        let response = chat_completions_control(LlamaJson(
            json!({"id": "chatcmpl-1", "action": "reasoning_end"}),
        ))
        .await;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
    }
}
