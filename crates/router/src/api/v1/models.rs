//! `GET /v1/models` and `GET /v1/models/{model_id}`.

use std::collections::BTreeSet;

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use axum_extra::extract::Query;
use bicycle_protocol::openai::{Model, ModelList};

use crate::{api::errors::openai_error, state::AppState};

#[derive(Debug, Default, serde::Deserialize)]
pub struct ModelListQuery {
    /// Return the whole repository instead of only loaded models.
    all: Option<bool>,
    /// Keep only models whose weights are present in the PC repository.
    downloaded: Option<bool>,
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

/// OpenAI-style model list of models loaded on connected workers.
///
/// By default only models currently loaded on a connected worker are listed:
/// models merely installed on disk stay out until loaded, and disappear once
/// unloaded or disconnected. `?all=true` restores the full repository list and
/// `?downloaded=true` narrows any list to models whose file is on the PC.
pub async fn list_models(
    State(state): State<AppState>,
    Query(query): Query<ModelListQuery>,
) -> Json<ModelList> {
    let available = if query.all == Some(true) {
        None
    } else {
        Some(loaded_model_ids(&state).await)
    };

    let models = state
        .repo
        .list()
        .into_iter()
        .filter(|m| query.downloaded != Some(true) || state.repo.is_downloaded(m))
        .filter(|m| available.as_ref().is_none_or(|ids| ids.contains(&m.id)))
        .map(|m| Model::new(m.id, "bicycle", 0))
        .collect();
    Json(ModelList::new(models))
}

/// `GET /v1/models/{model_id}`: one model, OpenAI shape.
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
    match state.repo.get(&model_id).filter(|_| visible) {
        Some(model) => Json(Model::new(model.id, "bicycle", 0)).into_response(),
        None => openai_error(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            message,
            Some("model"),
            Some("model_not_found"),
        ),
    }
}
