//! Model-router lifecycle endpoints modeled on llama-server's model router:
//! `POST /models/load`, `POST /models/unload`, `POST /models`, `DELETE /models`,
//! `GET /models/sse`, plus `GET /models/status` (since `GET /models` is reserved
//! for Bicycle's phone-facing manifest list).

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::time::Duration;

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use bicycle_protocol::v1::{
    LoadOptions, LoadRequest, RuntimeState, UnloadRequest, router_message, worker_message,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::{
    api::server::{LlamaJson, invalid_request, native_error, not_found, unavailable},
    control::{models::downloader::DownloadState, nodes::worker_link::RequestKind},
    inference::chat::mark_worker_model,
    state::AppState,
};

/// Load/unload timeout shared with `/control/workers/{device_id}/load|unload`.
const MODEL_CONTROL_TIMEOUT: Duration = Duration::from_secs(120);

async fn load_on_device(state: &AppState, device_id: &str, model_id: &str) -> Result<(), String> {
    let n_ctx = state
        .repo
        .load_n_ctx(model_id, None, state.config.worker.default_ctx);
    let _switch = state.scheduler.lock().await.begin_switch(device_id);
    let mut generation = state
        .workers
        .dispatch(
            device_id,
            RequestKind::Load,
            router_message::Body::Load(LoadRequest {
                model_id: model_id.to_owned(),
                options: Some(LoadOptions {
                    n_ctx,
                    ..LoadOptions::default()
                }),
            }),
        )
        .await
        .map_err(|err| err.to_string())?;

    loop {
        let frame = match tokio::time::timeout(MODEL_CONTROL_TIMEOUT, generation.next()).await {
            Err(_) => return Err("worker did not answer in time".to_owned()),
            Ok(None) => return Err("worker connection closed".to_owned()),
            Ok(Some(frame)) => frame,
        };
        match frame.body {
            Some(worker_message::Body::ModelState(model)) => {
                match RuntimeState::try_from(model.state) {
                    Ok(RuntimeState::Ready) => {
                        let ready_model = if model.model_id.is_empty() {
                            model_id.to_owned()
                        } else {
                            model.model_id
                        };
                        mark_worker_model(&state.inference(), device_id, Some(&ready_model)).await;
                        return Ok(());
                    }
                    Ok(RuntimeState::Failed) => return Err(model.error),
                    _ => {}
                }
            }
            Some(worker_message::Body::Error(err)) => return Err(err.message),
            _ => {}
        }
    }
}

async fn unload_on_device(state: &AppState, device_id: &str) -> Result<(), String> {
    let _switch = state.scheduler.lock().await.begin_switch(device_id);
    let mut generation = state
        .workers
        .dispatch(
            device_id,
            RequestKind::Load,
            router_message::Body::Unload(UnloadRequest {}),
        )
        .await
        .map_err(|err| err.to_string())?;

    loop {
        let frame = match tokio::time::timeout(MODEL_CONTROL_TIMEOUT, generation.next()).await {
            Err(_) => return Err("worker did not answer in time".to_owned()),
            Ok(None) => return Err("worker connection closed".to_owned()),
            Ok(Some(frame)) => frame,
        };
        match frame.body {
            Some(worker_message::Body::ModelState(model)) => {
                match RuntimeState::try_from(model.state) {
                    Ok(RuntimeState::Unloaded) => {
                        mark_worker_model(&state.inference(), device_id, None).await;
                        return Ok(());
                    }
                    Ok(RuntimeState::Failed) => return Err(model.error),
                    _ => {}
                }
            }
            Some(worker_message::Body::Error(err)) => return Err(err.message),
            _ => {}
        }
    }
}

fn model_known(
    state: &AppState,
    model: &str,
    statuses: &[bicycle_protocol::v1::DeviceStatus],
) -> bool {
    state.repo.get(model).is_some()
        || statuses
            .iter()
            .any(|s| s.active_model == model || s.installed_models.iter().any(|m| m == model))
}

/// `POST /models/load` with `{"model": "<id>", "device_id"?: "<worker>"}`.
pub async fn load_model(
    State(state): State<AppState>,
    LlamaJson(body): LlamaJson<Value>,
) -> Response {
    let model = body.get("model").and_then(Value::as_str).unwrap_or("");
    let statuses = state.workers.list().await;
    if model.is_empty() || !model_known(&state, model, &statuses) {
        return not_found("model is not found");
    }

    if let Some(device_id) = body.get("device_id").and_then(Value::as_str) {
        if !statuses.iter().any(|s| s.device_id == device_id) {
            return unavailable(format!("worker '{device_id}' is not online"));
        }
        if statuses
            .iter()
            .any(|s| s.device_id == device_id && s.active_model == model)
        {
            return invalid_request("model is already running");
        }
        return match load_on_device(&state, device_id, model).await {
            Ok(()) => Json(json!({ "success": true })).into_response(),
            Err(err) => native_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", err),
        };
    }

    // Pick an online worker that already has the model installed, else an idle
    // worker (Load pulls model files from the PC repository when missing).
    if statuses.is_empty() {
        return unavailable("no online worker available".to_owned());
    }
    if statuses.iter().all(|s| s.active_model == model) {
        return invalid_request("model is already running");
    }
    let not_running = |s: &&bicycle_protocol::v1::DeviceStatus| s.active_model != model;
    let idle_installed = statuses.iter().filter(|s| {
        not_running(s) && s.active_model.is_empty() && s.installed_models.iter().any(|m| m == model)
    });
    let idle_any = statuses
        .iter()
        .filter(|s| not_running(s) && s.active_model.is_empty());
    let installed = statuses
        .iter()
        .filter(|s| not_running(s) && s.installed_models.iter().any(|m| m == model));
    let any = statuses.iter().filter(not_running);

    let chosen = idle_installed
        .chain(idle_any)
        .chain(installed)
        .chain(any)
        .next()
        .map(|s| s.device_id.as_str());

    let Some(device_id) = chosen else {
        return unavailable("no online worker available".to_owned());
    };
    match load_on_device(&state, device_id, model).await {
        Ok(()) => Json(json!({ "success": true })).into_response(),
        Err(err) => native_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", err),
    }
}

/// `POST /models/unload` with `{"model": "<id>"}` (`?wait=1` accepted).
pub async fn unload_model(
    State(state): State<AppState>,
    Query(_query): Query<HashMap<String, String>>,
    LlamaJson(body): LlamaJson<Value>,
) -> Response {
    let model = body.get("model").and_then(Value::as_str).unwrap_or("");
    if model.is_empty() {
        return invalid_request("model must be a non-empty string");
    }
    let statuses = state.workers.list().await;
    let running: Vec<String> = statuses
        .iter()
        .filter(|s| s.active_model == model)
        .map(|s| s.device_id.clone())
        .collect();
    if running.is_empty() {
        if model_known(&state, model, &statuses) {
            return invalid_request("model is not running");
        }
        return invalid_request("model is not found");
    }

    let mut last_error = None;
    for device_id in running {
        if let Err(err) = unload_on_device(&state, &device_id).await {
            last_error = Some(err);
        }
    }
    match last_error {
        None => Json(json!({ "success": true })).into_response(),
        Some(err) => native_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", err),
    }
}

/// `POST /models` with `{"model": "<id>"}`: start downloading a repository model.
pub async fn create_model(
    State(state): State<AppState>,
    LlamaJson(body): LlamaJson<Value>,
) -> Response {
    let model = body.get("model").and_then(Value::as_str).unwrap_or("");
    if model.trim().is_empty() {
        return invalid_request("model must be a non-empty string");
    }
    let Some(manifest) = state.repo.get(model) else {
        return not_found(format!("model '{model}' not found in repository catalog"));
    };
    match state.downloads.start(manifest) {
        Ok(_snapshot) => Json(json!({ "success": true })).into_response(),
        Err(err) => invalid_request(err.to_string()),
    }
}

/// `DELETE /models?model=<id>`: cancel any active download, unload workers and remove cached files.
pub async fn delete_model(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let model = query.get("model").map(String::as_str).unwrap_or("");
    if model.is_empty() {
        return invalid_request("model must be a non-empty string");
    }
    let statuses = state.workers.list().await;
    for status in &statuses {
        if status.active_model == model {
            let _ = unload_on_device(&state, &status.device_id).await;
        }
    }
    if state.downloads.is_active(model) {
        state.downloads.cancel(model);
    }
    match state.downloads.delete(model, &[]).await {
        Ok(()) => Json(json!({ "success": true })).into_response(),
        Err(err) => invalid_request(err.to_string()),
    }
}

async fn model_status_map(state: &AppState) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for manifest in state.repo.list() {
        let mut status = "unloaded".to_owned();
        if let Some(job) = state.downloads.get(&manifest.id)
            && job.state.is_active()
        {
            status = "downloading".to_owned();
        }
        map.insert(manifest.id, status);
    }

    let statuses = state.workers.list().await;
    for s in &statuses {
        if s.active_model.is_empty() {
            continue;
        }
        match RuntimeState::try_from(s.runtime_state) {
            Ok(RuntimeState::Loading) => {
                map.insert(s.active_model.clone(), "loading".to_owned());
            }
            Ok(RuntimeState::Ready) => {
                map.insert(s.active_model.clone(), "loaded".to_owned());
            }
            _ => {}
        }
    }
    map
}

/// `GET /models/status`: model-router style `{"object": "list", "data": [...]}`.
///
/// Exposed at `/models/status` because `GET /models` serves Bicycle's phone-facing
/// manifest download list (OAI-compatible list is at `GET /v1/models`).
pub async fn list_models_status(State(state): State<AppState>) -> Json<Value> {
    let statuses_map = model_status_map(&state).await;
    let mut data = Vec::with_capacity(statuses_map.len());
    for (id, status) in statuses_map {
        let manifest = state.repo.get(&id);
        let mut entry = json!({
            "id": id,
            "aliases": [],
            "tags": [],
            "object": "model",
            "owned_by": "llamacpp",
            "created": bicycle_protocol::time::now_unix(),
            "status": {
                "value": status,
                "args": [],
            },
            "source": "models_dir",
            "can_remove": true,
        });
        if let Some(m) = manifest {
            entry["context_length"] = json!(m.n_ctx_max);
        }
        data.push(entry);
    }
    Json(json!({
        "data": data,
        "object": "list",
    }))
}

fn sse_frame(model: &str, event: &str, data: Value) -> Event {
    Event::default().data(
        json!({
            "model": model,
            "event": event,
            "data": data,
        })
        .to_string(),
    )
}

/// `GET /models/sse`: SSE feed of `{"model", "event", "data"}` frames.
///
/// Emits an initial `model_status` snapshot for every known model, forwards
/// router download progress/finish events, and pushes `model_status` changes
/// observed on workers every 3 seconds. Matches llama-server's framing of
/// `data: {"model": ..., "event": ..., "data": ...}` frames.
pub async fn models_sse(
    State(state): State<AppState>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(64);

    tokio::spawn(async move {
        let initial = model_status_map(&state).await;
        let mut last_seen = initial.clone();
        for (model, status) in &initial {
            if tx
                .send(Ok(sse_frame(
                    model,
                    "model_status",
                    json!({ "status": status }),
                )))
                .await
                .is_err()
            {
                return;
            }
        }

        let mut downloads_rx = state.downloads.subscribe();
        let mut ticker = tokio::time::interval(Duration::from_secs(3));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // The first immediate tick is consumed by the initial snapshot above.
        ticker.tick().await;

        loop {
            tokio::select! {
                recv = downloads_rx.recv() => {
                    match recv {
                        Ok(snapshot) => {
                            let model = snapshot.model_id.as_str();
                            match snapshot.state {
                                DownloadState::Queued | DownloadState::Downloading | DownloadState::Verifying => {
                                    if tx.send(Ok(sse_frame(
                                        model,
                                        "download_progress",
                                        json!({
                                            "progress": {
                                                "done": snapshot.received_bytes,
                                                "total": snapshot.total_bytes,
                                            },
                                            "state": snapshot.state.as_str(),
                                        }),
                                    ))).await.is_err() {
                                        return;
                                    }
                                }
                                DownloadState::Done => {
                                    if tx.send(Ok(sse_frame(model, "download_finished", json!({})))).await.is_err() {
                                        return;
                                    }
                                    last_seen.insert(model.to_owned(), "unloaded".to_owned());
                                }
                                DownloadState::Failed | DownloadState::Cancelled => {
                                    if tx.send(Ok(sse_frame(model, "download_failed", json!({})))).await.is_err() {
                                        return;
                                    }
                                }
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            downloads_rx = state.downloads.subscribe();
                        }
                    }
                }
                _ = ticker.tick() => {
                    let current = model_status_map(&state).await;
                    for (model, status) in &current {
                        if last_seen.get(model) != Some(status)
                            && tx
                                .send(Ok(sse_frame(model, "model_status", json!({ "status": status }))))
                                .await
                                .is_err()
                        {
                            return;
                        }
                    }
                    last_seen = current;
                }
            }
        }
    });

    Sse::new(ReceiverStream::new(rx)).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("ping"),
    )
}
