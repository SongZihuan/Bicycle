//! Device and worker model control endpoints (`/control/devices`, `/control/workers`).

use std::{convert::Infallible, time::Duration};
use tokio_stream::wrappers::ReceiverStream;

use axum::{
    Json,
    extract::{Path, State},
    http::HeaderMap,
    response::sse::{Event, Sse},
};
use bicycle_protocol::v1::{
    self, BusyPolicy as WireBusyPolicy, LoadOptions, LoadRequest, ModelInfo, RuntimeState,
    SwitchPhase, SwitchRequest, SyncPhase, SyncRequest, UnloadRequest, router_message,
    worker_message,
};
use serde::{Deserialize, Serialize};

use crate::{
    api::{RouterError, auth::authorize},
    control::{
        nodes::discovery::advertise_host,
        nodes::model_pull::file_server_base_url,
        nodes::worker_link::{RequestKind, SamplingPatch},
    },
    inference::chat::mark_worker_model,
    state::AppState,
};

/// How long a load/unload may take before the UI gives up (worker-protocol §7.2).
use tokio::sync::mpsc;

const MODEL_CONTROL_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Deserialize)]
pub struct RenameDeviceBody {
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeviceView {
    pub device_id: String,
    pub name: String,
}

/// `PATCH /control/devices/{device_id}` with `{ "name": "..." }`.
///
/// Renames a paired device. The name is locked afterwards, so a later `Hello`
/// from the worker does not overwrite it.
pub async fn rename_device(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<RenameDeviceBody>,
) -> Result<Json<DeviceView>, RouterError> {
    authorize(&state, &headers)?;
    let name = body.name.trim();
    if name.is_empty() {
        return Err(RouterError::bad_request("name is required"));
    }
    if name.chars().count() > 64 {
        return Err(RouterError::bad_request(
            "name is too long (max 64 characters)",
        ));
    }
    {
        let mut registry = state.registry.lock().expect("registry poisoned");
        let entry = registry
            .get_mut(&device_id)
            .ok_or_else(|| RouterError::device_not_found(&device_id))?;
        entry.name = name.to_owned();
        entry.name_locked = true;
        registry.save()?;
    }
    Ok(Json(DeviceView {
        device_id,
        name: name.to_owned(),
    }))
}

#[derive(Debug, Clone, Serialize)]
pub struct RemovedDeviceView {
    pub removed: String,
}

/// `DELETE /control/devices/{device_id}`: forget a paired device and drop its live
/// connection. The phone has to pair again before it can reconnect.
pub async fn remove_device(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<RemovedDeviceView>, RouterError> {
    authorize(&state, &headers)?;
    {
        let mut registry = state.registry.lock().expect("registry poisoned");
        if registry.remove(&device_id).is_none() {
            return Err(RouterError::device_not_found(&device_id));
        }
        registry.save()?;
    }
    state.workers.unregister(&device_id).await;
    state.scheduler.lock().await.remove_worker(&device_id);
    Ok(Json(RemovedDeviceView { removed: device_id }))
}

// ============================================================================
// Worker model control
// ============================================================================

#[derive(Debug, Clone, Deserialize)]
pub struct LoadBody {
    pub model_id: String,
    /// Defaults to the catalog `n_ctx_default` (or `worker.default_ctx`),
    /// capped by catalog `n_ctx_max`.
    #[serde(default)]
    pub n_ctx: Option<u32>,
}

/// Final state of a load/unload request.
#[derive(Debug, Clone, Serialize)]
pub struct ControlOutcome {
    pub device_id: String,
    pub model_id: String,
    /// `ready`, `unloaded` or `failed`.
    pub state: String,
    pub error: String,
}

/// `POST /control/workers/{device_id}/load` with `{ "model_id": "...", "n_ctx": 4096 }`.
pub async fn load_worker(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<LoadBody>,
) -> Result<Json<ControlOutcome>, RouterError> {
    authorize(&state, &headers)?;
    if body.model_id.trim().is_empty() {
        return Err(RouterError::bad_request("model_id is required"));
    }

    let n_ctx = state
        .repo
        .load_n_ctx(&body.model_id, body.n_ctx, state.config.worker.default_ctx);
    // Keep the worker out of routing for the whole operation: the scheduler
    // only learns the new model when the worker reports it.
    let _switch = state.scheduler.lock().await.begin_switch(&device_id);
    let mut generation = state
        .workers
        .dispatch(
            &device_id,
            RequestKind::Load,
            router_message::Body::Load(LoadRequest {
                model_id: body.model_id.clone(),
                options: Some(LoadOptions {
                    n_ctx,
                    ..LoadOptions::default()
                }),
            }),
        )
        .await?;

    let mut outcome = ControlOutcome {
        device_id,
        model_id: body.model_id,
        state: "failed".to_owned(),
        error: String::new(),
    };

    loop {
        let frame = match tokio::time::timeout(MODEL_CONTROL_TIMEOUT, generation.next()).await {
            Err(_) => {
                outcome.error = "worker did not answer in time".to_owned();
                break;
            }
            Ok(None) => {
                outcome.error = "worker connection closed".to_owned();
                break;
            }
            Ok(Some(frame)) => frame,
        };
        match frame.body {
            Some(worker_message::Body::ModelState(model)) => {
                match RuntimeState::try_from(model.state) {
                    Ok(RuntimeState::Ready) => {
                        outcome.model_id = model.model_id;
                        outcome.state = "ready".to_owned();
                        break;
                    }
                    Ok(RuntimeState::Failed) => {
                        outcome.model_id = model.model_id;
                        outcome.error = model.error;
                        break;
                    }
                    _ => {}
                }
            }
            Some(worker_message::Body::Error(err)) => {
                outcome.error = err.message;
                break;
            }
            _ => {}
        }
    }

    if outcome.state == "ready" {
        mark_worker_model(
            &state.inference(),
            &outcome.device_id,
            Some(&outcome.model_id),
        )
        .await;
    }
    Ok(Json(outcome))
}

/// `POST /control/workers/{device_id}/unload`.
pub async fn unload_worker(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<ControlOutcome>, RouterError> {
    authorize(&state, &headers)?;

    // Unloading changes the active model: no request may be placed meanwhile.
    let _switch = state.scheduler.lock().await.begin_switch(&device_id);
    let mut generation = state
        .workers
        .dispatch(
            &device_id,
            RequestKind::Load,
            router_message::Body::Unload(UnloadRequest {}),
        )
        .await?;

    let mut outcome = ControlOutcome {
        device_id,
        model_id: String::new(),
        state: "failed".to_owned(),
        error: String::new(),
    };

    loop {
        let frame = match tokio::time::timeout(MODEL_CONTROL_TIMEOUT, generation.next()).await {
            Err(_) => {
                outcome.error = "worker did not answer in time".to_owned();
                break;
            }
            Ok(None) => {
                outcome.error = "worker connection closed".to_owned();
                break;
            }
            Ok(Some(frame)) => frame,
        };
        match frame.body {
            Some(worker_message::Body::ModelState(model)) => {
                match RuntimeState::try_from(model.state) {
                    Ok(RuntimeState::Unloaded) => {
                        outcome.model_id = model.model_id;
                        outcome.state = "unloaded".to_owned();
                        break;
                    }
                    Ok(RuntimeState::Failed) => {
                        outcome.model_id = model.model_id;
                        outcome.error = model.error;
                        break;
                    }
                    _ => {}
                }
            }
            Some(worker_message::Body::Error(err)) => {
                outcome.error = err.message;
                break;
            }
            _ => {}
        }
    }

    if outcome.state == "unloaded" {
        mark_worker_model(&state.inference(), &outcome.device_id, None).await;
    }
    Ok(Json(outcome))
}

// ============================================================================
// Switch / sync / delete commands
// ============================================================================

/// How long a switch may take: drain (300 s) plus load and warmup (120 s).
const SWITCH_TIMEOUT: Duration = Duration::from_secs(600);

/// How long a worker has to drop a model from disk.
const DELETE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Deserialize)]
pub struct SwitchBody {
    pub model_id: String,
    /// `drain` (default), `cancel` or `queue`.
    #[serde(default)]
    pub on_busy: Option<String>,
    /// Let the worker sync the model first when it is missing.
    #[serde(default)]
    pub auto_sync: bool,
    /// Context size for the target; defaults to catalog `n_ctx_default` (or
    /// `worker.default_ctx`), capped by catalog `n_ctx_max`.
    #[serde(default)]
    pub n_ctx: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SwitchOutcome {
    pub device_id: String,
    pub model_id: String,
    /// `ready` or `failed`.
    pub state: String,
    /// Last reported phase: draining, unloading, loading, warmup, ready, failed.
    pub phase: String,
    pub error: String,
}

/// `POST /control/workers/{device_id}/switch` with `{ "model_id": "...", ... }`.
///
/// Waits for the switch to finish (drain + unload + load + warmup) and returns
/// the final phase. Use `on_busy` = `cancel` to abort running generations, or
/// `queue` to wait for them indefinitely.
pub async fn switch_worker(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<SwitchBody>,
) -> Result<Json<SwitchOutcome>, RouterError> {
    authorize(&state, &headers)?;
    if body.model_id.trim().is_empty() {
        return Err(RouterError::bad_request("model_id is required"));
    }

    // auto_sync: the worker cannot download by itself (the router owns the
    // repository and the file server), so pull the model first.
    if body.auto_sync && !worker_has_model(&state, &device_id, &body.model_id).await {
        sync_before_switch(&state, &device_id, &body.model_id).await?;
    }

    let on_busy = match body.on_busy.as_deref() {
        Some("cancel") => WireBusyPolicy::Cancel as i32,
        Some("queue") => WireBusyPolicy::Queue as i32,
        _ => WireBusyPolicy::Drain as i32,
    };
    // Keep the worker out of routing until the switch reports its outcome.
    let _switch = state.scheduler.lock().await.begin_switch(&device_id);
    let mut generation = state
        .workers
        .dispatch(
            &device_id,
            RequestKind::Switch,
            router_message::Body::Switch(SwitchRequest {
                model_id: body.model_id.clone(),
                on_busy,
                auto_sync: body.auto_sync,
                n_ctx: state.repo.load_n_ctx(
                    &body.model_id,
                    body.n_ctx,
                    state.config.worker.default_ctx,
                ),
            }),
        )
        .await?;

    let mut outcome = SwitchOutcome {
        device_id,
        model_id: body.model_id,
        state: "failed".to_owned(),
        phase: "draining".to_owned(),
        error: String::new(),
    };

    loop {
        let frame = match tokio::time::timeout(SWITCH_TIMEOUT, generation.next()).await {
            Err(_) => {
                outcome.error = "worker did not finish the switch in time".to_owned();
                break;
            }
            Ok(None) => {
                outcome.error = "worker connection closed".to_owned();
                break;
            }
            Ok(Some(frame)) => frame,
        };
        match frame.body {
            Some(worker_message::Body::SwitchEvent(event)) => {
                outcome.phase = switch_phase_name(event.phase).to_owned();
                match SwitchPhase::try_from(event.phase) {
                    Ok(SwitchPhase::Ready) => {
                        outcome.state = "ready".to_owned();
                        break;
                    }
                    Ok(SwitchPhase::Failed) => {
                        outcome.error = event.error;
                        break;
                    }
                    _ => {}
                }
            }
            Some(worker_message::Body::Error(err)) => {
                outcome.error = err.message;
                break;
            }
            _ => {}
        }
    }

    if outcome.state == "ready" {
        mark_worker_model(
            &state.inference(),
            &outcome.device_id,
            Some(&outcome.model_id),
        )
        .await;
    }
    Ok(Json(outcome))
}

#[derive(Debug, Clone, Deserialize)]
pub struct DeleteModelBody {
    pub model_id: String,
}

/// `POST /control/workers/{device_id}/delete-model` with `{ "model_id": "..." }`.
///
/// Removes a synced model from the phone. The worker refuses while the model
/// is active or still syncing; success is confirmed by its refreshed status.
pub async fn delete_worker_model(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<DeleteModelBody>,
) -> Result<Json<ControlOutcome>, RouterError> {
    authorize(&state, &headers)?;
    if body.model_id.trim().is_empty() {
        return Err(RouterError::bad_request("model_id is required"));
    }

    let mut generation = state
        .workers
        .dispatch(
            &device_id,
            RequestKind::Delete,
            router_message::Body::DeleteModel(v1::DeleteModelRequest {
                model_id: body.model_id.clone(),
            }),
        )
        .await?;

    let mut outcome = ControlOutcome {
        device_id: device_id.clone(),
        model_id: body.model_id.clone(),
        state: "failed".to_owned(),
        error: String::new(),
    };
    let deadline = tokio::time::Instant::now() + DELETE_TIMEOUT;
    loop {
        // Surface a worker-side refusal (active model, sync in progress, ...).
        if let Some(frame) = generation.try_next()
            && let Some(worker_message::Body::Error(err)) = frame.body
        {
            outcome.error = err.message;
            break;
        }
        // Success shows up as the worker's refreshed DeviceStatus.
        match state.workers.status(&device_id).await {
            Some(status)
                if !status
                    .installed_models
                    .iter()
                    .any(|id| id == &body.model_id) =>
            {
                outcome.state = "deleted".to_owned();
                break;
            }
            None => {
                outcome.error = "worker is not connected".to_owned();
                break;
            }
            _ => {}
        }
        if tokio::time::Instant::now() >= deadline {
            outcome.error = "worker did not delete the model in time".to_owned();
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(Json(outcome))
}

fn switch_phase_name(value: i32) -> &'static str {
    match SwitchPhase::try_from(value) {
        Ok(SwitchPhase::Draining) => "draining",
        Ok(SwitchPhase::Unloading) => "unloading",
        Ok(SwitchPhase::Loading) => "loading",
        Ok(SwitchPhase::Warmup) => "warmup",
        Ok(SwitchPhase::Ready) => "ready",
        Ok(SwitchPhase::Failed) => "failed",
        _ => "unknown",
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct SyncBody {
    pub model_id: String,
    #[serde(default)]
    pub wifi_only: bool,
    #[serde(default)]
    pub charging_only: bool,
}

/// One `SyncProgress` frame as sent to the UI.
#[derive(Debug, Clone, Serialize)]
pub struct SyncView {
    pub model_id: String,
    pub phase: String,
    pub received_bytes: u64,
    pub total_bytes: u64,
    pub error: String,
    pub evicted_models: Vec<String>,
    /// URL the phone downloads from (router file server or mirror).
    pub url: String,
}

fn sync_phase_name(value: i32) -> &'static str {
    match SyncPhase::try_from(value) {
        Ok(SyncPhase::Downloading) => "downloading",
        Ok(SyncPhase::Verifying) => "verifying",
        Ok(SyncPhase::Done) => "done",
        Ok(SyncPhase::Failed) => "failed",
        _ => "unknown",
    }
}

/// `POST /control/workers/{device_id}/sync` with `{ "model_id": "...", ... }`.
///
/// Streams `SyncProgress` frames as SSE until the phone finishes (or fails).
/// Dropping the stream sends `Stop` and cancels the sync on the worker.
pub async fn sync_worker(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<SyncBody>,
) -> Result<Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>>, RouterError> {
    authorize(&state, &headers)?;
    let request = build_sync_request(
        &state,
        &device_id,
        &body.model_id,
        body.wifi_only,
        body.charging_only,
    )?;

    let mut generation = state
        .workers
        .dispatch(
            &device_id,
            RequestKind::Sync,
            router_message::Body::Sync(request),
        )
        .await?;

    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(32);
    tokio::spawn(async move {
        let mut terminated = false;
        while let Some(frame) = generation.next().await {
            let (view, terminal) = match frame.body {
                Some(worker_message::Body::SyncProgress(progress)) => (
                    SyncView {
                        model_id: progress.model_id,
                        phase: sync_phase_name(progress.phase).to_owned(),
                        received_bytes: progress.received_bytes,
                        total_bytes: progress.total_bytes,
                        error: progress.error,
                        evicted_models: progress.evicted_models,
                        url: progress.url,
                    },
                    matches!(
                        SyncPhase::try_from(progress.phase),
                        Ok(SyncPhase::Done | SyncPhase::Failed)
                    ),
                ),
                Some(worker_message::Body::Error(err)) => (
                    SyncView {
                        model_id: String::new(),
                        phase: "failed".to_owned(),
                        received_bytes: 0,
                        total_bytes: 0,
                        error: err.message,
                        evicted_models: Vec::new(),
                        url: String::new(),
                    },
                    true,
                ),
                _ => continue,
            };
            let event =
                Event::default().data(serde_json::to_string(&view).expect("sync view serializes"));
            terminated = terminal;
            if tx.send(Ok(event)).await.is_err() || terminal {
                break;
            }
        }
        if !terminated {
            // The worker connection ended mid-sync. Close the SSE with a
            // terminal frame, otherwise the UI stays "syncing" forever.
            let view = SyncView {
                model_id: String::new(),
                phase: "failed".to_owned(),
                received_bytes: 0,
                total_bytes: 0,
                error: "worker disconnected".to_owned(),
                evicted_models: Vec::new(),
                url: String::new(),
            };
            let event =
                Event::default().data(serde_json::to_string(&view).expect("sync view serializes"));
            let _ = tx.send(Ok(event)).await;
        }
    });

    Ok(Sse::new(ReceiverStream::new(rx)))
}

/// Build the `SyncRequest` that pushes `model_id` to `device_id`.
fn build_sync_request(
    state: &AppState,
    device_id: &str,
    model_id: &str,
    wifi_only: bool,
    charging_only: bool,
) -> Result<SyncRequest, RouterError> {
    let manifest = state
        .repo
        .get(model_id)
        .ok_or_else(|| RouterError::model_not_found(model_id))?;
    if !state.repo.is_downloaded(&manifest) {
        return Err(RouterError::conflict(
            "the model is not downloaded on the PC yet",
        ));
    }
    let (download_token, peer) = {
        let registry = state.registry.lock().expect("registry poisoned");
        let device = registry.get(device_id).ok_or_else(|| {
            RouterError::conflict(format!("device {device_id:?} is not paired yet"))
        })?;
        (
            device.token.clone(),
            device
                .last_addr
                .as_deref()
                .and_then(|addr| addr.parse().ok()),
        )
    };
    let download_url = format!(
        "{}/models/{}/{}",
        file_server_base_url(&advertise_host(&state.config), state.config.port, peer),
        manifest.id,
        manifest.file
    );
    tracing::info!(
        model = %manifest.id,
        device = %device_id,
        download_url = %download_url,
        mirrors = %crate::control::models::repo::mirror_urls(&manifest).len(),
        "syncing model to worker"
    );
    Ok(SyncRequest {
        model: Some(ModelInfo {
            id: manifest.id.clone(),
            display_name: manifest.display_name.clone(),
            file: manifest.file.clone(),
            size_bytes: manifest.size_bytes,
            sha256: manifest.sha256.clone(),
            quant: manifest.quant.clone().unwrap_or_default(),
            n_ctx_max: manifest.n_ctx_max,
            min_ram_mb: manifest.min_ram_mb.unwrap_or(0),
            min_free_disk_mb: manifest.min_free_disk_mb.unwrap_or(0),
        }),
        wifi_only,
        charging_only,
        download_url,
        download_token,
        mirror_urls: crate::control::models::repo::mirror_urls(&manifest),
    })
}

/// Whether the connected worker already has `model_id` on disk.
async fn worker_has_model(state: &AppState, device_id: &str, model_id: &str) -> bool {
    state
        .workers
        .status(device_id)
        .await
        .is_some_and(|status| status.installed_models.iter().any(|id| id == model_id))
}

/// Push a model to the worker and wait for the terminal frame.
///
/// Used by `switch` when `auto_sync` is set: switching only makes sense once
/// the model is on the phone.
async fn sync_before_switch(
    state: &AppState,
    device_id: &str,
    model_id: &str,
) -> Result<(), RouterError> {
    let request = build_sync_request(state, device_id, model_id, false, false)?;
    let mut generation = state
        .workers
        .dispatch(
            device_id,
            RequestKind::Sync,
            router_message::Body::Sync(request),
        )
        .await?;
    loop {
        let Some(frame) = generation.next().await else {
            return Err(RouterError::conflict(
                "worker disconnected during the model sync",
            ));
        };
        match frame.body {
            Some(worker_message::Body::SyncProgress(progress)) => {
                match SyncPhase::try_from(progress.phase) {
                    Ok(SyncPhase::Done) => return Ok(()),
                    Ok(SyncPhase::Failed) => {
                        let message = if progress.error.is_empty() {
                            "model sync failed".to_owned()
                        } else {
                            progress.error
                        };
                        return Err(RouterError::conflict(message));
                    }
                    _ => {}
                }
            }
            Some(worker_message::Body::Error(err)) => {
                return Err(RouterError::conflict(err.message));
            }
            _ => {}
        }
    }
}

/// `PUT /control/workers/{device_id}/sampling`: save router-side default
/// sampling parameters for a device. Unset fields fall back to the phone's
/// reported defaults; an all-null body clears the overrides.
pub async fn set_worker_sampling(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<SamplingPatch>,
) -> Result<Json<serde_json::Value>, RouterError> {
    authorize(&state, &headers)?;
    state
        .workers
        .set_sampling_patch(&device_id, body.clone())
        .await
        .map_err(RouterError::bad_request)?;
    let merged = state.workers.default_sampling(&device_id).await;
    Ok(Json(serde_json::json!({
        "saved": true,
        "sampling_overrides": if body.is_empty() { None } else { Some(body) },
        "default_sampling": merged.map(|s| super::overview::SamplingParamsView::from(&s)),
    })))
}
