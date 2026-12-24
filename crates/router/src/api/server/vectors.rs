//! Native embeddings (`/embedding`, `/embeddings`) and reranking
//! (`/rerank`, `/reranking`, `/v1/rerank`, `/v1/reranking`).

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use bicycle_protocol::{openai::EmbeddingsRequest, v1::EmbedRequest};
use serde_json::{Value, json};

use crate::{
    api::server::{
        LlamaJson, default_embedding_model_id, embed_error_native, invalid_request, native_error,
        not_found, not_supported,
    },
    inference::{embeddings::dispatch_embed, upstream},
    state::AppState,
};

fn extract_texts(value: &Value) -> Result<Vec<String>, Response> {
    match value {
        Value::String(text) if !text.is_empty() => Ok(vec![text.clone()]),
        Value::String(_) => Err(invalid_request("Input content cannot be empty")),
        Value::Array(items) if !items.is_empty() => items
            .iter()
            .map(|item| match item {
                Value::String(s) if !s.is_empty() => Ok(s.clone()),
                Value::Object(map) if map.get("content").is_some() => extract_texts(&map["content"])
                    .map(|parts| parts.join("")),
                Value::Object(map) if map.get("type").and_then(Value::as_str) == Some("text") => map
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| invalid_request("text content part requires a string `text`")),
                _ => Err(invalid_request(
                    "Input must be a string or an array of strings (token ID inputs are not supported).",
                )),
            })
            .collect(),
        _ => Err(invalid_request(
            "\"input\" must be a non-empty string or a non-empty array of strings.",
        )),
    }
}

fn normalize_l2(vector: &mut [f32]) {
    let norm: f32 = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm.is_finite() && norm > 1e-12 {
        for v in vector {
            *v /= norm;
        }
    }
}

fn to_native_embeddings(vectors: Vec<(u32, Vec<f32>)>, normalize: bool) -> Value {
    let mut items: Vec<Value> = vectors
        .into_iter()
        .map(|(index, mut vector)| {
            if normalize {
                normalize_l2(&mut vector);
            }
            // llama-server non-OAI `server_task_result_embd` emits `embedding`
            // as an array of vectors (one pooled vector per sequence).
            json!({ "index": index, "embedding": [vector] })
        })
        .collect();
    items.sort_by_key(|item| item.get("index").and_then(Value::as_u64).unwrap_or(0));
    Value::Array(items)
}

/// `POST /embedding` and non-OAI `POST /embeddings`.
pub async fn embedding(
    State(state): State<AppState>,
    LlamaJson(body): LlamaJson<Value>,
) -> Response {
    let input_value = body.get("input").or_else(|| body.get("content")).cloned();
    let Some(input_value) = input_value else {
        return invalid_request("\"input\" or \"content\" must be provided");
    };
    let inputs = match extract_texts(&input_value) {
        Ok(inputs) => inputs,
        Err(response) => return response,
    };
    let normalize = body
        .get("embd_normalize")
        .and_then(Value::as_i64)
        .unwrap_or(2)
        > 0;

    let Some(model) =
        default_embedding_model_id(&state, body.get("model").and_then(Value::as_str)).await
    else {
        return crate::api::server::unavailable(
            "No embedding model is loaded and none was specified in `model`",
        );
    };

    let worker_request = EmbedRequest {
        model_id: model.clone(),
        inputs: inputs.clone(),
    };

    let fallback = match upstream::resolve_target(&state.config.upstreams, &state.repo, &model) {
        upstream::ModelTarget::Upstream(provider) => {
            return upstream_native_embedding(provider, &model, &inputs, normalize).await;
        }
        upstream::ModelTarget::Unknown => {
            return not_found(format!("model '{model}' not found"));
        }
        upstream::ModelTarget::Local { fallback } => fallback,
    };

    match dispatch_embed(&state.inference(), &worker_request).await {
        Ok(response) => {
            let pairs: Vec<(u32, Vec<f32>)> = response
                .embeddings
                .into_iter()
                .map(|frame| (frame.index, frame.vector))
                .collect();
            Json(to_native_embeddings(pairs, normalize)).into_response()
        }
        Err(err) => {
            if let Some(provider) = fallback
                && upstream::can_fallback_embed(&err)
            {
                return upstream_native_embedding(provider, &model, &inputs, normalize).await;
            }
            embed_error_native(err)
        }
    }
}

async fn upstream_native_embedding(
    provider: &crate::config::UpstreamProvider,
    public_model: &str,
    inputs: &[String],
    normalize: bool,
) -> Response {
    let upstream_model = provider.upstream_model(public_model);
    let req: EmbeddingsRequest = match serde_json::from_value(json!({
        "model": upstream_model,
        "input": inputs,
    })) {
        Ok(req) => req,
        Err(err) => return invalid_request(format!("invalid embedding request: {err}")),
    };
    let response = upstream::embeddings(provider, &req, &upstream_model).await;
    if !response.status().is_success() {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
            .await
            .unwrap_or_default();
        let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let message = value
            .pointer("/error/message")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("upstream embedding failed with HTTP {status}"));
        return native_error(status, "invalid_request_error", message);
    }
    let bytes = match axum::body::to_bytes(response.into_body(), 64 * 1024 * 1024).await {
        Ok(bytes) => bytes,
        Err(err) => return native_error(StatusCode::BAD_GATEWAY, "server_error", err.to_string()),
    };
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(err) => return native_error(StatusCode::BAD_GATEWAY, "server_error", err.to_string()),
    };
    let Some(data) = value.get("data").and_then(Value::as_array) else {
        return native_error(
            StatusCode::BAD_GATEWAY,
            "server_error",
            "upstream embedding response has no data array",
        );
    };
    let mut vectors = Vec::with_capacity(data.len());
    for item in data {
        let index = item.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
        let vector: Vec<f32> = item
            .get("embedding")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_f64)
                    .map(|v| v as f32)
                    .collect()
            })
            .unwrap_or_default();
        vectors.push((index, vector));
    }
    Json(to_native_embeddings(vectors, normalize)).into_response()
}

/// Extract a rerank document text from a plain string or `{"text": ...}` object.
fn rerank_item_text(item: &Value) -> Result<String, Response> {
    match item {
        Value::String(text) => Ok(text.clone()),
        Value::Object(map) => {
            if map.contains_key("video")
                || map.contains_key("fps")
                || map.contains_key("max_frames")
            {
                return Err(invalid_request(
                    "video/fps/max_frames are not supported for rerank input",
                ));
            }
            match map.get("text") {
                Some(Value::String(text)) => Ok(text.clone()),
                Some(Value::Array(parts)) if parts.iter().all(Value::is_string) => Ok(parts
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("")),
                None | Some(Value::Null) => Ok(String::new()),
                Some(_) => Err(invalid_request(
                    "\"text\" must be a string or an array of strings",
                )),
            }
        }
        _ => Err(invalid_request(
            "rerank input must be a string or an object of the form {\"text\": ...}",
        )),
    }
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    if n == 0 {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for i in 0..n {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    if na <= 1e-20 || nb <= 1e-20 {
        return 0.0;
    }
    (dot / (na.sqrt() * nb.sqrt())).clamp(-1.0, 1.0)
}

/// Format rerank output exactly like llama-server `format_response_rerank`
/// (Jina API for `documents`, TEI API for `texts`).
pub fn format_rerank_response(
    model: &str,
    scores: Vec<(usize, f64)>,
    tokens_evaluated: u64,
    is_tei: bool,
    texts: &[String],
    top_n: i64,
    return_text: bool,
) -> Value {
    let mut elements: Vec<(f64, Value)> = Vec::with_capacity(scores.len());
    for (index, score) in scores {
        let mut elem = if is_tei {
            json!({ "index": index, "score": score })
        } else {
            json!({ "index": index, "relevance_score": score })
        };
        if is_tei
            && return_text
            && let Some(text) = texts.get(index)
        {
            elem["text"] = json!(text);
        }
        elements.push((score, elem));
    }
    elements.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| a.1["index"].as_u64().cmp(&b.1["index"].as_u64()))
    });
    let limit = usize::try_from(top_n.max(0)).unwrap_or(usize::MAX);
    let results: Vec<Value> = elements
        .into_iter()
        .take(limit)
        .map(|(_, elem)| elem)
        .collect();

    if is_tei {
        return Value::Array(results);
    }
    json!({
        "model": model,
        "object": "list",
        "usage": {
            "prompt_tokens": tokens_evaluated,
            "total_tokens": tokens_evaluated,
        },
        "results": results,
    })
}

/// `POST /rerank`, `/reranking`, `/v1/rerank`, `/v1/reranking`.
///
/// Cross-encoder scoring is not part of Bicycle's worker RPC: local reranking
/// scores `(1 + cosine(query, doc)) / 2` from the model's embeddings (mapped into
/// `[0, 1]`). OpenAI-compatible upstreams receive a direct `/rerank` relay.
pub async fn rerank(State(state): State<AppState>, LlamaJson(body): LlamaJson<Value>) -> Response {
    let is_tei = body.get("texts").is_some();
    let Some(query_value) = body.get("query") else {
        return invalid_request("\"query\" must be provided");
    };
    let query = match rerank_item_text(query_value) {
        Ok(text) if !text.is_empty() => text,
        Ok(_) => return invalid_request("\"query\" must be non-empty"),
        Err(response) => return response,
    };
    let docs_value = body.get("documents").or_else(|| body.get("texts"));
    let Some(Value::Array(doc_items)) = docs_value else {
        return invalid_request("\"documents\" must be a non-empty array of strings or objects");
    };
    if doc_items.is_empty() {
        return invalid_request("\"documents\" must be a non-empty array of strings or objects");
    }
    let mut documents = Vec::with_capacity(doc_items.len());
    for item in doc_items {
        match rerank_item_text(item) {
            Ok(text) => documents.push(text),
            Err(response) => return response,
        }
    }
    let top_n = body
        .get("top_n")
        .and_then(Value::as_i64)
        .unwrap_or(documents.len() as i64);
    if top_n < 0 {
        return invalid_request("\"top_n\" must be >= 0");
    }
    let return_text = body
        .get("return_text")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let model = default_embedding_model_id(&state, body.get("model").and_then(Value::as_str)).await;

    if let Some(model_name) = &model
        && let upstream::ModelTarget::Upstream(provider) =
            upstream::resolve_target(&state.config.upstreams, &state.repo, model_name)
    {
        let mut fwd = body.clone();
        fwd["model"] = json!(provider.upstream_model(model_name));
        let root = provider
            .base_url
            .trim()
            .trim_end_matches('/')
            .strip_suffix("/v1")
            .map(str::to_owned)
            .unwrap_or_else(|| provider.base_url.trim().trim_end_matches('/').to_owned());
        return upstream::native_post(provider, format!("{root}/rerank"), fwd).await;
    }

    let Some(model) = model else {
        return unavailable_no_model();
    };
    if state.repo.get(&model).is_none()
        && !state
            .workers
            .list()
            .await
            .iter()
            .any(|s| s.active_model == model || s.installed_models.contains(&model))
        && !state.config.upstreams.iter().any(|p| p.serves(&model))
    {
        return not_found(format!("model '{model}' not found"));
    }

    let mut all_inputs = Vec::with_capacity(documents.len() + 1);
    all_inputs.push(query);
    all_inputs.extend(documents.iter().cloned());
    let embed_request = EmbedRequest {
        model_id: model.clone(),
        inputs: all_inputs,
    };
    let response = match dispatch_embed(&state.inference(), &embed_request).await {
        Ok(response) => response,
        Err(err) => return embed_error_native(err),
    };
    let mut vectors: Vec<(u32, Vec<f32>)> = response
        .embeddings
        .into_iter()
        .map(|frame| (frame.index, frame.vector))
        .collect();
    vectors.sort_by_key(|(index, _)| *index);
    let query_vector = vectors
        .iter()
        .find(|(index, _)| *index == 0)
        .map(|(_, v)| v.clone())
        .unwrap_or_default();

    let scores: Vec<(usize, f64)> = vectors
        .iter()
        .filter_map(|(index, vec)| {
            let doc_index = index.checked_sub(1)? as usize;
            if doc_index >= documents.len() {
                return None;
            }
            let similarity = f64::from(cosine(&query_vector, vec));
            Some((doc_index, (1.0 + similarity) * 0.5))
        })
        .collect();

    Json(format_rerank_response(
        &model,
        scores,
        u64::from(response.prompt_tokens),
        is_tei,
        &documents,
        top_n,
        return_text,
    ))
    .into_response()
}

fn unavailable_no_model() -> Response {
    not_supported(
        "Reranking needs an embedding model (`model` field or a worker with an active model).",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rerank_formats_jina_and_tei_sorted_top_n() {
        let texts = vec!["d0".to_owned(), "d1".to_owned(), "d2".to_owned()];
        let jina = format_rerank_response(
            "m",
            vec![(0, 0.2), (1, 0.9), (2, 0.5)],
            12,
            false,
            &texts,
            2,
            false,
        );
        assert_eq!(jina["object"], json!("list"));
        assert_eq!(
            jina["results"][0],
            json!({"index": 1, "relevance_score": 0.9})
        );
        assert_eq!(jina["usage"]["prompt_tokens"], json!(12));
        assert!(jina["results"].get(2).is_none());

        let tei = format_rerank_response("m", vec![(0, 0.2), (1, 0.9)], 5, true, &texts, 2, true);
        assert_eq!(
            tei,
            json!([
                {"index": 1, "score": 0.9, "text": "d1"},
                {"index": 0, "score": 0.2, "text": "d0"}
            ])
        );
    }

    #[test]
    fn cosine_is_symmetric_and_bounded() {
        assert!((cosine(&[1.0, 0.0], &[1.0, 0.0]) - 1.0).abs() < 1e-6);
        assert!((cosine(&[1.0, 0.0], &[0.0, 1.0])).abs() < 1e-6);
        assert!((cosine(&[1.0], &[-1.0]) + 1.0).abs() < 1e-6);
    }

    #[test]
    fn normalize_l2_produces_unit_vector() {
        let mut v = vec![3.0, 4.0];
        normalize_l2(&mut v);
        assert!((v[0] - 0.6).abs() < 1e-6);
        assert!((v[1] - 0.8).abs() < 1e-6);
    }
}
