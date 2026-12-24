//! Model download queue and model repository management endpoints.

use std::convert::Infallible;

use axum::{
    Json,
    extract::{Path, State},
    http::HeaderMap,
    response::{
        Response,
        sse::{Event, Sse},
    },
};
use serde::{Deserialize, Serialize};
use tokio_stream::{StreamExt as _, wrappers::BroadcastStream};

use crate::{
    api::{
        auth::authorize,
        errors::{download_error, model_not_found},
    },
    control::downloader::{DownloadSnapshot, SourceProbe},
    state::AppState,
};

#[derive(Debug, Clone, Serialize)]
pub struct DownloadListView {
    pub downloads: Vec<DownloadSnapshot>,
    pub usage_bytes: u64,
    pub max_bytes: u64,
}

/// `GET /control/downloads`: queue snapshot plus repository disk usage.
pub async fn list_downloads(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<DownloadListView>, Response> {
    authorize(&state, &headers)?;
    Ok(Json(DownloadListView {
        downloads: state.downloads.list(),
        usage_bytes: state.downloads.usage_bytes(),
        max_bytes: state.downloads.max_bytes(),
    }))
}

/// `GET /control/downloads/events`: SSE stream of download progress events.
pub async fn download_events(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>>, Response> {
    authorize(&state, &headers)?;
    let stream =
        BroadcastStream::new(state.downloads.subscribe()).filter_map(|event| match event {
            Ok(snapshot) => Some(Ok(Event::default().data(
                serde_json::to_string(&snapshot).expect("download snapshot serializes"),
            ))),
            // Lagging subscribers miss events; `/control/downloads` has the latest
            // state of every job.
            Err(_) => None,
        });
    Ok(Sse::new(stream))
}

/// `DELETE /control/downloads`: drop finished records (model files and `.part`
/// caches are kept).
pub async fn clear_downloads(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, Response> {
    authorize(&state, &headers)?;
    Ok(Json(
        serde_json::json!({ "cleared": state.downloads.clear_finished() }),
    ))
}

/// `POST /control/downloads/{model_id}`: queue a repository model for download.
///
/// The optional body `{ "source": "<url>" }` makes that address the first one
/// tried; the rest of the manifest stays as fallback.
pub async fn start_download(
    State(state): State<AppState>,
    Path(model_id): Path<String>,
    headers: HeaderMap,
    body: Option<Json<StartDownloadBody>>,
) -> Result<Json<DownloadSnapshot>, Response> {
    authorize(&state, &headers)?;
    let manifest = state
        .repo
        .get(&model_id)
        .ok_or_else(|| model_not_found(&model_id))?;
    let source = body.and_then(|Json(body)| body.source);
    state
        .downloads
        .start_with_source(manifest, source.as_deref())
        .map(Json)
        .map_err(download_error)
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct StartDownloadBody {
    /// Address to try first; must be listed in the model's sources.
    #[serde(default)]
    pub source: Option<String>,
}

/// `POST /control/models/{model_id}/sources/probe`: check every download
/// source of a repository model from this machine's network.
pub async fn probe_model_sources(
    State(state): State<AppState>,
    Path(model_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<SourceProbeView>, Response> {
    authorize(&state, &headers)?;
    let manifest = state
        .repo
        .get(&model_id)
        .ok_or_else(|| model_not_found(&model_id))?;
    let results = state.downloads.probe_sources(&manifest).await;
    Ok(Json(SourceProbeView { model_id, results }))
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceProbeView {
    pub model_id: String,
    pub results: Vec<SourceProbe>,
}

/// `POST /control/downloads/{model_id}/cancel`: stop an active download.
pub async fn cancel_download(
    State(state): State<AppState>,
    Path(model_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<DownloadSnapshot>, Response> {
    authorize(&state, &headers)?;
    state
        .downloads
        .cancel(&model_id)
        .map(Json)
        .ok_or_else(|| model_not_found(&model_id))
}

/// `DELETE /control/models/{model_id}`: remove model files from the PC repository.
///
/// Refused while the model is downloading or installed on a connected worker.
pub async fn delete_model(
    State(state): State<AppState>,
    Path(model_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, Response> {
    authorize(&state, &headers)?;
    let referenced: Vec<String> = state
        .workers
        .list()
        .await
        .iter()
        .flat_map(|status| {
            let mut ids = status.installed_models.clone();
            if !status.active_model.is_empty() {
                ids.push(status.active_model.clone());
            }
            ids
        })
        .collect();
    state
        .downloads
        .delete(&model_id, &referenced)
        .await
        .map_err(download_error)?;
    Ok(Json(serde_json::json!({ "deleted": model_id })))
}
