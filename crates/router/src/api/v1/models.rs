//! `GET /v1/models` and `GET /v1/models/{model_id}`.
//!
//! Model objects carry the union of the OpenAI `Model` and Anthropic `ModelInfo`
//! fields so both official SDKs (`async-openai` `client.models()`) and
//! `anthropic` `client.models()` can parse the same endpoints directly.

use std::collections::BTreeSet;

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use axum_extra::extract::Query;
use bicycle_protocol::manifest::ModelType;
use serde_json::{Value, json};

use crate::state::AppState;

#[derive(Debug, Default, serde::Deserialize)]
pub struct ModelListQuery {
    /// Return the whole repository instead of only loaded models.
    all: Option<bool>,
    /// Keep only models whose weights are present in the PC repository.
    downloaded: Option<bool>,
    /// Filter repository models by `model_type` (`chat` or `embedding`).
    model_type: Option<ModelType>,
    /// Anthropic cursor pagination page size (1..=1000).
    limit: Option<i64>,
    after_id: Option<String>,
    before_id: Option<String>,
}

/// Models currently loaded in memory on connected workers.
///
/// Workers push `DeviceStatus` on connect and on every model switch, so this
/// set follows the devices' live loaded state without a separate registry.
async fn loaded_model_ids(state: &AppState) -> BTreeSet<String> {
    state
        .workers
        .list()
        .await
        .into_iter()
        .map(|status| status.active_model)
        .filter(|id| !id.is_empty())
        .collect()
}

fn model_value(
    id: &str,
    owned_by: &str,
    display_name: &str,
    max_input_tokens: Option<u32>,
    model_type: ModelType,
) -> Value {
    json!({
        "id": id,
        "object": "model",
        "created": 0,
        "owned_by": owned_by,
        "type": "model",
        "model_type": model_type,
        "display_name": display_name,
        // Epoch release timestamp: allowed by Anthropic when unknown.
        "created_at": "1970-01-01T00:00:00Z",
        "deprecated_at": null,
        "line": null,
        "max_input_tokens": max_input_tokens.map(i64::from),
        "max_tokens": null,
        "retires_at": null,
        "capabilities": null,
        "lifecycle": "active",
    })
}

fn model_id(item: &Value) -> Option<&str> {
    item.get("id").and_then(Value::as_str)
}

/// OpenAI-style model list of models loaded on connected workers, with
/// Anthropic-compatible `display_name`/`type`/`created_at` fields and cursor
/// pagination (`limit`, `after_id`, `before_id`) when those query params appear.
///
/// By default only models currently loaded on a connected worker are listed:
/// models merely installed on disk stay out until loaded, and disappear once
/// unloaded or disconnected. `?all=true` restores the full repository list and
/// `?downloaded=true` narrows any list to models whose file is on the PC.
pub async fn list_models(
    State(state): State<AppState>,
    Query(query): Query<ModelListQuery>,
) -> Json<Value> {
    let available = if query.all == Some(true) {
        None
    } else {
        Some(loaded_model_ids(&state).await)
    };

    let mut models: Vec<Value> = state
        .repo
        .list()
        .into_iter()
        .filter(|m| query.downloaded != Some(true) || state.repo.is_downloaded(m))
        .filter(|m| query.model_type.is_none_or(|t| m.model_type == t))
        .filter(|m| available.as_ref().is_none_or(|ids| ids.contains(&m.id)))
        .map(|m| {
            let model_type = m.model_type;
            model_value(
                &m.id,
                "bicycle",
                &m.display_name,
                Some(m.n_ctx_max),
                model_type,
            )
        })
        .collect();
    let mut listed: BTreeSet<String> = models
        .iter()
        .filter_map(model_id)
        .map(str::to_owned)
        .collect();
    // Configured upstream models are always served by the router, regardless of
    // local worker load state.
    if state.config.routing.enabled
        && listed.insert(crate::inference::routing::AUTO_MODEL.to_owned())
    {
        models.push(model_value(
            crate::inference::routing::AUTO_MODEL,
            "bicycle",
            "Auto (intent routing)",
            None,
            ModelType::Chat,
        ));
    }
    for provider in &state.config.upstreams {
        for id in provider.models.iter().filter(|id| id.as_str() != "*") {
            if listed.insert(id.clone()) {
                models.push(model_value(id, &provider.name, id, None, ModelType::Chat));
            }
        }
        for id in provider.model_map.keys() {
            if listed.insert(id.clone()) {
                models.push(model_value(id, &provider.name, id, None, ModelType::Chat));
            }
        }
    }
    models.sort_by(|a, b| model_id(a).cmp(&model_id(b)));

    let paginate = query.limit.is_some() || query.after_id.is_some() || query.before_id.is_some();
    let (page, has_more) = if paginate {
        let start = query
            .after_id
            .as_deref()
            .and_then(|cursor| models.iter().position(|m| model_id(m) == Some(cursor)))
            .map_or(0, |idx| idx + 1);
        let end = query
            .before_id
            .as_deref()
            .and_then(|cursor| models.iter().position(|m| model_id(m) == Some(cursor)))
            .unwrap_or(models.len())
            .max(start);
        let window = &models[start..end];
        let limit = query.limit.unwrap_or(20).clamp(1, 1000) as usize;
        // `before_id` pages backward: return items immediately preceding the
        // cursor (tail of the window), not the head.
        let page_window = if query.before_id.is_some() {
            &window[window.len().saturating_sub(limit)..]
        } else {
            &window[..window.len().min(limit)]
        };
        let page: Vec<Value> = page_window.to_vec();
        let has_more = window.len() > limit;
        (page, has_more)
    } else {
        (models, false)
    };

    let first_id = page.first().and_then(model_id).map(str::to_owned);
    let last_id = page.last().and_then(model_id).map(str::to_owned);
    Json(json!({
        "object": "list",
        "data": page,
        "has_more": has_more,
        "first_id": first_id,
        "last_id": last_id,
    }))
}

/// `GET /v1/models/{model_id}`: one model, dual OpenAI/Anthropic shape.
///
/// Like the list endpoint, a model is visible by default only while loaded on
/// a connected worker; pass `?all=true` to look up any repository entry.
pub async fn get_model(
    State(state): State<AppState>,
    Path(model_id): Path<String>,
    Query(query): Query<ModelListQuery>,
) -> Response {
    let visible = query.all == Some(true) || loaded_model_ids(&state).await.contains(&model_id);
    let message = if visible {
        format!("The model `{model_id}` does not exist.")
    } else {
        format!("The model `{model_id}` is not loaded on any connected worker.")
    };
    match state
        .repo
        .get(&model_id)
        .filter(|_| visible)
        .filter(|entry| query.model_type.is_none_or(|t| entry.model_type == t))
    {
        Some(entry) => Json(model_value(
            &entry.id,
            "bicycle",
            &entry.display_name,
            Some(entry.n_ctx_max),
            entry.model_type,
        ))
        .into_response(),
        None => {
            if let Some(provider) = state
                .config
                .upstreams
                .iter()
                .find(|provider| provider.serves_exact(&model_id))
            {
                return Json(model_value(
                    &model_id,
                    &provider.name,
                    &model_id,
                    None,
                    ModelType::Chat,
                ))
                .into_response();
            }
            (
                StatusCode::NOT_FOUND,
                Json(json!({
                    "type": "error",
                    "error": {
                        "type": "not_found_error",
                        "message": message,
                        "param": "model",
                        "code": "model_not_found",
                    }
                })),
            )
                .into_response()
        }
    }
}
