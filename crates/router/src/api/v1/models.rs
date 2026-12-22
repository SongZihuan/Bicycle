//! `GET /v1/models` and `GET /v1/models/{model_id}`.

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
    /// Return the whole repository instead of only usable models.
    all: Option<bool>,
    /// Keep only models whose weights are present in the PC repository.
    downloaded: Option<bool>,
}

/// OpenAI-style model list backed by the repository.
///
/// By default only models that can actually answer a request are listed:
/// those installed on a connected worker (an inactive model is loaded on
/// demand). `?all=true` restores the full repository list and
/// `?downloaded=true` narrows any list to models whose file is on the PC.
pub async fn list_models(
    State(state): State<AppState>,
    Query(query): Query<ModelListQuery>,
) -> Json<ModelList> {
    let available = if query.all == Some(true) {
        None
    } else {
        let mut ids = std::collections::HashSet::new();
        for status in state.workers.list().await {
            ids.extend(status.installed_models);
            if !status.active_model.is_empty() {
                ids.insert(status.active_model);
            }
        }
        Some(ids)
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
pub async fn get_model(State(state): State<AppState>, Path(model_id): Path<String>) -> Response {
    match state.repo.get(&model_id) {
        Some(model) => Json(Model::new(model.id, "bicycle", 0)).into_response(),
        None => openai_error(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            format!("The model `{model_id}` does not exist."),
            Some("model"),
            Some("model_not_found"),
        ),
    }
}
