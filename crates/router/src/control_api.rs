//! Desktop UI API (`/control/*`): router overview and worker model control.
//!
//! These endpoints are for the local desktop client, not for phones. They are
//! protected by the router's pairing token (the same secret phones present in
//! `Hello`); the desktop UI obtains it from `pairing.json`.

use std::{convert::Infallible, path::PathBuf, time::Duration};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
};
use bicycle_protocol::{
    manifest::ModelSource,
    v1::{
        self, BusyPolicy as WireBusyPolicy, LoadOptions, LoadRequest, ModelInfo, RuntimeState,
        SwitchPhase, SwitchRequest, SyncPhase, SyncRequest, UnloadRequest, router_message,
        worker_message,
    },
    version::PROTOCOL_VERSION,
};
use qrcodegen::{QrCode, QrCodeEcc};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_stream::{
    StreamExt as _,
    wrappers::{BroadcastStream, ReceiverStream},
};

use crate::{
    chat::mark_worker_model,
    downloader::{DownloadError, DownloadSnapshot, SourceProbe},
    http::AppState,
    pairing::{PairingRequest, constant_time_eq},
    worker_link::{LinkError, RequestKind},
};

/// How long a load/unload may take before the UI gives up (worker-protocol §7.2).
const MODEL_CONTROL_TIMEOUT: Duration = Duration::from_secs(120);

// ============================================================================
// Overview
// ============================================================================

#[derive(Debug, Clone, Serialize)]
pub struct Overview {
    pub router: RouterView,
    pub workers: Vec<WorkerView>,
    pub models: Vec<ModelView>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RouterView {
    pub id: String,
    pub name: String,
    pub protocol_version: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkerView {
    pub device_id: String,
    pub name: String,
    /// OS family reported at registration: `android`, `pc`, ...
    pub platform: Option<String>,
    /// Marketing model name reported at registration.
    pub model: Option<String>,
    /// OS version reported at registration.
    pub os_version: Option<String>,
    pub online: bool,
    pub active_model: Option<String>,
    pub installed_models: Vec<String>,
    pub battery_percent: u32,
    pub temp_c: f32,
    pub queue_depth: u32,
    pub tokens_per_sec: f32,
    pub backend: String,
    pub runtime_state: String,
    pub last_addr: Option<String>,
    /// The device is in the paired-device registry (so it can be managed).
    pub paired: bool,
    /// Last successful registration, unix seconds as reported by the worker.
    pub last_seen: Option<String>,
    /// Worker app version reported at registration.
    pub app_version: Option<String>,
    /// Model the phone runs by default, reported at registration even while
    /// nothing is loaded.
    pub default_model: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelView {
    pub id: String,
    pub display_name: String,
    pub family: Option<String>,
    pub quant: Option<String>,
    pub params_b: Option<f32>,
    pub size_bytes: u64,
    pub n_ctx_max: u32,
    pub n_ctx_default: Option<u32>,
    /// Builtin badge key or image URL, when the manifest sets one.
    pub logo: Option<String>,
    /// The GGUF file is present in the repository.
    pub downloaded: bool,
    /// Download addresses from the manifest, in priority order.
    pub sources: Vec<ModelSource>,
}

/// `GET /control/overview`: router identity, every paired/connected worker and the
/// model repository in one snapshot (the UI polls this).
pub async fn overview(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Overview>, Response> {
    authorize(&state, &headers)?;

    let statuses = state.workers.list().await;
    let registry = state.registry.lock().expect("registry poisoned");

    let mut workers: Vec<WorkerView> = Vec::new();
    for entry in registry.iter() {
        let status = statuses.iter().find(|s| s.device_id == entry.id);
        workers.push(WorkerView {
            device_id: entry.id.clone(),
            name: entry.name.clone(),
            platform: entry.platform.clone(),
            model: entry.model.clone(),
            os_version: entry.os_version.clone(),
            online: status.is_some(),
            active_model: status.and_then(|s| non_empty(&s.active_model)),
            installed_models: status
                .map(|s| s.installed_models.clone())
                .unwrap_or_default(),
            battery_percent: status.map(|s| s.battery_percent).unwrap_or(0),
            temp_c: status.map(|s| s.temp_c).unwrap_or(0.0),
            queue_depth: status.map(|s| s.queue_depth).unwrap_or(0),
            tokens_per_sec: status.map(|s| s.tokens_per_sec).unwrap_or(0.0),
            backend: status
                .map(|s| backend_name(s.backend).to_owned())
                .unwrap_or_default(),
            runtime_state: status
                .map(|s| runtime_state_name(s.runtime_state).to_owned())
                .unwrap_or_else(|| "offline".to_owned()),
            last_addr: entry.last_addr.clone(),
            paired: true,
            last_seen: entry.last_seen.clone(),
            app_version: entry.app_version.clone(),
            default_model: entry.default_model.clone(),
        });
    }
    // Workers that connected without a registry entry (tests, manual pairing).
    for status in &statuses {
        if registry.get(&status.device_id).is_none() {
            workers.push(WorkerView {
                device_id: status.device_id.clone(),
                name: status.device_id.clone(),
                platform: None,
                model: None,
                os_version: None,
                online: true,
                active_model: non_empty(&status.active_model),
                installed_models: status.installed_models.clone(),
                battery_percent: status.battery_percent,
                temp_c: status.temp_c,
                queue_depth: status.queue_depth,
                tokens_per_sec: status.tokens_per_sec,
                backend: backend_name(status.backend).to_owned(),
                runtime_state: runtime_state_name(status.runtime_state).to_owned(),
                last_addr: None,
                paired: false,
                last_seen: None,
                app_version: None,
                default_model: None,
            });
        }
    }

    let models = state
        .repo
        .list()
        .into_iter()
        .map(|m| ModelView {
            id: m.id.clone(),
            display_name: m.display_name.clone(),
            family: m.family.clone(),
            quant: m.quant.clone(),
            params_b: m.params_b,
            size_bytes: m.size_bytes,
            n_ctx_max: m.n_ctx_max,
            n_ctx_default: m.n_ctx_default,
            logo: m.logo.clone(),
            downloaded: state.repo.is_downloaded(&m),
            sources: m.sources.clone(),
        })
        .collect();

    let identity = state.pairing.identity();
    Ok(Json(Overview {
        router: RouterView {
            id: identity.router_id.clone(),
            name: identity.router_name.clone(),
            protocol_version: PROTOCOL_VERSION,
        },
        workers,
        models,
    }))
}

fn non_empty(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

fn backend_name(value: i32) -> &'static str {
    match v1::Backend::try_from(value) {
        Ok(v1::Backend::Cpu) => "cpu",
        Ok(v1::Backend::Vulkan) => "vulkan",
        Ok(v1::Backend::Metal) => "metal",
        Ok(v1::Backend::Qnn) => "qnn",
        Ok(v1::Backend::Coreml) => "coreml",
        _ => "unknown",
    }
}

fn runtime_state_name(value: i32) -> &'static str {
    match RuntimeState::try_from(value) {
        Ok(RuntimeState::Unloaded) => "unloaded",
        Ok(RuntimeState::Loading) => "loading",
        Ok(RuntimeState::Ready) => "ready",
        Ok(RuntimeState::Unloading) => "unloading",
        Ok(RuntimeState::Failed) => "failed",
        _ => "unknown",
    }
}

// ============================================================================
// Paired devices
// ============================================================================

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
) -> Result<Json<DeviceView>, Response> {
    authorize(&state, &headers)?;
    let name = body.name.trim();
    if name.is_empty() {
        return Err(bad_request("name is required"));
    }
    if name.chars().count() > 64 {
        return Err(bad_request("name is too long (max 64 characters)"));
    }
    {
        let mut registry = state.registry.lock().expect("registry poisoned");
        let entry = registry
            .get_mut(&device_id)
            .ok_or_else(|| device_not_found(&device_id))?;
        entry.name = name.to_owned();
        entry.name_locked = true;
        registry.save().map_err(|err| internal(err.to_string()))?;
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
) -> Result<Json<RemovedDeviceView>, Response> {
    authorize(&state, &headers)?;
    {
        let mut registry = state.registry.lock().expect("registry poisoned");
        if registry.remove(&device_id).is_none() {
            return Err(device_not_found(&device_id));
        }
        registry.save().map_err(|err| internal(err.to_string()))?;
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
    /// Defaults to `worker.default_ctx` from the router config.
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
) -> Result<Json<ControlOutcome>, Response> {
    authorize(&state, &headers)?;
    if body.model_id.trim().is_empty() {
        return Err(bad_request("model_id is required"));
    }

    let n_ctx = body.n_ctx.unwrap_or(state.config.worker.default_ctx);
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
        .await
        .map_err(link_error)?;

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
        mark_worker_model(&state, &outcome.device_id, Some(&outcome.model_id)).await;
    }
    Ok(Json(outcome))
}

/// `POST /control/workers/{device_id}/unload`.
pub async fn unload_worker(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<ControlOutcome>, Response> {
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
        .await
        .map_err(link_error)?;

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
        mark_worker_model(&state, &outcome.device_id, None).await;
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
    /// Context size for the target; defaults to `worker.default_ctx`.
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
) -> Result<Json<SwitchOutcome>, Response> {
    authorize(&state, &headers)?;
    if body.model_id.trim().is_empty() {
        return Err(bad_request("model_id is required"));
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
                n_ctx: body.n_ctx.unwrap_or(state.config.worker.default_ctx),
            }),
        )
        .await
        .map_err(link_error)?;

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
        mark_worker_model(&state, &outcome.device_id, Some(&outcome.model_id)).await;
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
) -> Result<Json<ControlOutcome>, Response> {
    authorize(&state, &headers)?;
    if body.model_id.trim().is_empty() {
        return Err(bad_request("model_id is required"));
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
        .await
        .map_err(link_error)?;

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
) -> Result<Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>>, Response> {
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
        .await
        .map_err(link_error)?;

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
) -> Result<SyncRequest, Response> {
    let manifest = state
        .repo
        .get(model_id)
        .ok_or_else(|| model_not_found(model_id))?;
    if !state.repo.is_downloaded(&manifest) {
        return Err(conflict("the model is not downloaded on the PC yet"));
    }
    let download_token = {
        let registry = state.registry.lock().expect("registry poisoned");
        registry
            .get(device_id)
            .map(|device| device.token.clone())
            .ok_or_else(|| conflict(&format!("device {device_id:?} is not paired yet")))?
    };
    let download_url = format!(
        "http://{}:{}/models/{}/{}",
        advertise_host(&state.config),
        state.config.port,
        manifest.id,
        manifest.file
    );
    tracing::info!(
        model = %manifest.id,
        device = %device_id,
        download_url = %download_url,
        mirrors = %crate::repo::mirror_urls(&manifest).len(),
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
        mirror_urls: crate::repo::mirror_urls(&manifest),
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
) -> Result<(), Response> {
    let request = build_sync_request(state, device_id, model_id, false, false)?;
    let mut generation = state
        .workers
        .dispatch(
            device_id,
            RequestKind::Sync,
            router_message::Body::Sync(request),
        )
        .await
        .map_err(link_error)?;
    loop {
        let Some(frame) = generation.next().await else {
            return Err(conflict("worker disconnected during the model sync"));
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
                        return Err(conflict(&message));
                    }
                    _ => {}
                }
            }
            Some(worker_message::Body::Error(err)) => return Err(conflict(&err.message)),
            _ => {}
        }
    }
}

// ============================================================================
// Model downloads
// ============================================================================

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

// ============================================================================
// Logs
// ============================================================================

/// Default and maximum number of log lines returned by `/control/logs`.
const LOG_LINES_DEFAULT: usize = 300;
const LOG_LINES_MAX: usize = 2000;
/// Bytes read from the end of the file: enough for the requested lines.
const LOG_TAIL_BYTES: u64 = 512 * 1024;

/// One parsed log line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LogLine {
    /// Timestamp as written by tracing, e.g. `2026-12-20T04:50:32.379042Z`.
    pub ts: String,
    /// `TRACE`, `DEBUG`, `INFO`, `WARN`, `ERROR` or `OTHER`.
    pub level: String,
    /// Everything after the level.
    pub message: String,
}

/// `GET /control/logs` response: the tail of the newest rolling log file.
#[derive(Debug, Clone, Serialize)]
pub struct LogPage {
    pub file: Option<String>,
    pub lines: Vec<LogLine>,
    /// The file held more matching lines than were returned.
    pub truncated: bool,
}

#[derive(Debug, Deserialize)]
pub struct LogQuery {
    #[serde(default)]
    pub limit: Option<usize>,
    /// Minimum level: `info` keeps info/warn/error, `warn` keeps warn/error.
    #[serde(default)]
    pub level: Option<String>,
}

/// `GET /control/logs?limit=300&level=warn`: tail of the newest rolling log file.
pub async fn logs(
    State(state): State<AppState>,
    Query(query): Query<LogQuery>,
    headers: HeaderMap,
) -> Result<Json<LogPage>, Response> {
    authorize(&state, &headers)?;
    let config = &state.config.log;
    let empty = LogPage {
        file: None,
        lines: Vec::new(),
        truncated: false,
    };
    if !config.file {
        return Ok(Json(empty));
    }
    let Some(path) = newest_log_file(&config.dir, &config.file_prefix) else {
        return Ok(Json(empty));
    };
    let limit = query
        .limit
        .unwrap_or(LOG_LINES_DEFAULT)
        .clamp(1, LOG_LINES_MAX);
    let (lines, truncated) = read_log_tail(&path, limit, query.level.as_deref())
        .map_err(|err| internal(format!("read {}: {err}", path.display())))?;
    Ok(Json(LogPage {
        file: Some(path.display().to_string()),
        lines,
        truncated,
    }))
}

/// Newest `<prefix>` / `<prefix>.*` file in `dir` (daily files sort by date).
fn newest_log_file(dir: &std::path::Path, prefix: &str) -> Option<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && is_log_file(path, prefix))
        .collect();
    files.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    files.into_iter().next()
}

fn is_log_file(path: &std::path::Path, prefix: &str) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == prefix || name.starts_with(&format!("{prefix}.")))
}

/// Reads the last [`LOG_TAIL_BYTES`] of `path` and returns the newest matching
/// lines (at most `limit`), plus whether older matching lines were dropped.
fn read_log_tail(
    path: &std::path::Path,
    limit: usize,
    level: Option<&str>,
) -> std::io::Result<(Vec<LogLine>, bool)> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(LOG_TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::with_capacity((len - start) as usize);
    file.read_to_end(&mut bytes)?;

    let text = String::from_utf8_lossy(&bytes);
    // A tail can start mid-line: drop the first partial line.
    let mut lines: Vec<LogLine> = text
        .lines()
        .skip(if start > 0 { 1 } else { 0 })
        .filter_map(parse_log_line)
        .collect();
    if let Some(level) = level {
        let minimum = severity(level.trim()).unwrap_or(0);
        lines.retain(|line| severity(&line.level).unwrap_or(0) >= minimum);
    }
    let truncated = lines.len() > limit;
    if truncated {
        lines.drain(..lines.len() - limit);
    }
    Ok((lines, truncated))
}

/// One tracing line: `2026-12-20T…Z  INFO message`. Lines without a level
/// (e.g. continuation lines) are kept as `OTHER`.
fn parse_log_line(raw: &str) -> Option<LogLine> {
    let raw = raw.trim_end_matches('\r');
    if raw.is_empty() {
        return None;
    }
    let (ts, rest) = raw.split_once(' ')?;
    let rest = rest.trim_start();
    let (level, message) = match rest.split_once(' ') {
        Some((level, message)) if severity(level).is_some() => {
            (level.to_owned(), message.to_owned())
        }
        _ => ("OTHER".to_owned(), rest.to_owned()),
    };
    Some(LogLine {
        ts: ts.to_owned(),
        level,
        message,
    })
}

/// Numeric severity used for minimum-level filtering.
fn severity(level: &str) -> Option<u8> {
    match level.to_ascii_uppercase().as_str() {
        "TRACE" => Some(1),
        "DEBUG" => Some(2),
        "INFO" | "OTHER" => Some(3),
        "WARN" => Some(4),
        "ERROR" => Some(5),
        _ => None,
    }
}

// ============================================================================
// Pairing
// ============================================================================

#[derive(Debug, Clone, Serialize)]
pub struct PairingView {
    pub router_id: String,
    pub router_name: String,
    /// Host the phone should dial.
    pub host: String,
    /// Worker gRPC port.
    pub port: u16,
    pub endpoint: String,
    pub secret: String,
    pub expires_unix: u64,
    pub now_unix: u64,
    /// The exact QR payload text (JSON).
    pub payload: String,
    /// Clipboard-friendly `bicycle://pair?payload=…` link for the app.
    pub pair_url: String,
    /// Rendered QR code, ready to embed as an SVG data URL.
    pub qr_svg: String,
    pub fingerprint: Option<String>,
}

/// `GET /control/pairing`: QR payload and rendered SVG for the phone to scan.
pub async fn pairing(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<PairingView>, Response> {
    authorize(&state, &headers)?;
    Ok(Json(pairing_view(&state)))
}

/// `POST /control/pairing/rotate`: invalidate the current QR and issue a new one.
pub async fn rotate_pairing(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<PairingView>, Response> {
    authorize(&state, &headers)?;
    state.pairing.consume_pairing_secret().map_err(|err| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ControlError {
                error: err.to_string(),
            }),
        )
            .into_response()
    })?;
    Ok(Json(pairing_view(&state)))
}

/// `GET /control/pairing/requests`: phones waiting for console approval.
pub async fn pairing_requests(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<PairingRequest>>, Response> {
    authorize(&state, &headers)?;
    Ok(Json(state.pairing.approvals().list()))
}

#[derive(Debug, Clone, Deserialize)]
pub struct PairingDecisionBody {
    pub approve: bool,
}

/// `POST /control/pairing/requests/{id}` with `{ "approve": true }`.
pub async fn decide_pairing_request(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<PairingDecisionBody>,
) -> Result<Json<serde_json::Value>, Response> {
    authorize(&state, &headers)?;
    if !state.pairing.approvals().decide(&id, body.approve) {
        return Err(conflict(&format!(
            "pairing request {id:?} is no longer pending"
        )));
    }
    Ok(Json(serde_json::json!({
        "id": id,
        "approved": body.approve,
    })))
}

fn pairing_view(state: &AppState) -> PairingView {
    let host = advertise_host(&state.config);
    let port = state.config.worker_port;
    let payload = state.pairing.qr_payload(host.clone(), port);
    let payload_text = payload.to_qr_string();
    let pair_url = payload.to_pair_url();
    let (secret, expires_unix) = state.pairing.pairing_secret();
    PairingView {
        router_id: payload.router_id.clone(),
        router_name: payload.router_name.clone(),
        endpoint: format!("{host}:{port}"),
        host,
        port,
        fingerprint: payload.fingerprint.clone(),
        qr_svg: qr_svg(&payload_text),
        payload: payload_text,
        pair_url,
        secret,
        expires_unix,
        now_unix: crate::pairing::now_unix(),
    }
}

/// Host the phone should dial: explicit config first, then a concrete bind
/// address, then the best LAN address of this machine.
pub(crate) fn advertise_host(config: &crate::config::RouterConfig) -> String {
    if let Some(host) = &config.advertise_host {
        return host.clone();
    }
    if config.bind != "0.0.0.0"
        && config.bind != "::"
        && let Ok(ip) = config.bind.parse::<std::net::IpAddr>()
    {
        return ip.to_string();
    }
    auto_host().unwrap_or_else(|| "127.0.0.1".to_owned())
}

/// Best guess for the address a phone on the LAN can reach.
///
/// The default-route address wins when it is a private IPv4 (the usual Wi-Fi
/// case). VPN adapters (e.g. `198.18.0.0/15`) are skipped in favour of a
/// private interface address.
fn auto_host() -> Option<String> {
    // The library reports the address of the default route: the interface a
    // phone on the same network reaches.
    let routed = local_ip_address::local_ip().ok();

    if let Some(std::net::IpAddr::V4(ip)) = routed
        && ip.is_private()
        && !ip.is_link_local()
    {
        return Some(ip.to_string());
    }
    if let Some(ip) = private_interface_ip() {
        return Some(ip.to_string());
    }
    routed.map(|ip| ip.to_string())
}

/// Lowercase name fragments of adapters that belong to virtual networks
/// (VMs, containers, VPN tunnels). A phone on the LAN cannot reach them.
const VIRTUAL_INTERFACE_HINTS: &[&str] = &[
    "vethernet",
    "hyper-v",
    "wsl",
    "vmware",
    "virtualbox",
    "vbox",
    "docker",
    "tailscale",
    "zerotier",
    "wireguard",
    "tun",
    "tap",
    "wg",
];

/// True for adapter names that look like a virtual network interface.
fn is_virtual_interface(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    VIRTUAL_INTERFACE_HINTS
        .iter()
        .any(|hint| name.contains(hint))
}

/// First non-loopback, non-link-local private IPv4 from the interface list.
///
/// Virtual adapters are skipped while a physical one is available: their
/// addresses (e.g. WSL's `172.26.80.1`) would win the numeric sort over the
/// real Wi-Fi address (`192.168.1.105`) even though no phone can reach them.
fn private_interface_ip() -> Option<std::net::Ipv4Addr> {
    let interfaces = if_addrs::get_if_addrs().ok()?;
    let candidates: Vec<(&str, std::net::Ipv4Addr)> = interfaces
        .iter()
        .filter(|iface| !iface.is_loopback())
        .filter_map(|iface| match &iface.addr {
            if_addrs::IfAddr::V4(v4) => Some((iface.name.as_str(), v4.ip)),
            if_addrs::IfAddr::V6(_) => None,
        })
        .filter(|(_, ip)| ip.is_private() && !ip.is_link_local())
        .collect();
    let mut ips: Vec<_> = candidates
        .iter()
        .filter(|(name, _)| !is_virtual_interface(name))
        .map(|(_, ip)| *ip)
        .collect();
    if ips.is_empty() {
        ips = candidates.iter().map(|(_, ip)| *ip).collect();
    }
    ips.sort();
    ips.dedup();
    ips.first().copied()
}

/// Render text as an SVG QR code: one rect per horizontal run of modules.
fn qr_svg(text: &str) -> String {
    let Ok(code) = QrCode::encode_text(text, QrCodeEcc::Medium) else {
        return String::new();
    };
    const BORDER: i32 = 2;
    let size = code.size() + BORDER * 2;
    let mut svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {size} {size}" shape-rendering="crispEdges"><rect width="{size}" height="{size}" fill="#ffffff"/>"##
    );
    for y in 0..code.size() {
        let mut x = 0;
        while x < code.size() {
            if !code.get_module(x, y) {
                x += 1;
                continue;
            }
            let start = x;
            while x < code.size() && code.get_module(x, y) {
                x += 1;
            }
            svg.push_str(&format!(
                r##"<rect x="{}" y="{}" width="{}" height="1" fill="#000000"/>"##,
                start + BORDER,
                y + BORDER,
                x - start
            ));
        }
    }
    svg.push_str("</svg>");
    svg
}

// ============================================================================
// Errors / auth
// ============================================================================

#[derive(Debug, Clone, Serialize)]
pub struct ControlError {
    pub error: String,
}

fn bad_request(message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(ControlError {
            error: message.to_owned(),
        }),
    )
        .into_response()
}

fn conflict(message: &str) -> Response {
    (
        StatusCode::CONFLICT,
        Json(ControlError {
            error: message.to_owned(),
        }),
    )
        .into_response()
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(ControlError {
            error: "unauthorized".to_owned(),
        }),
    )
        .into_response()
}

fn internal(message: impl Into<String>) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ControlError {
            error: message.into(),
        }),
    )
        .into_response()
}

fn device_not_found(device_id: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(ControlError {
            error: format!("device {device_id:?} is not paired"),
        }),
    )
        .into_response()
}

fn link_error(err: LinkError) -> Response {
    let status = match err {
        LinkError::Offline(_) => StatusCode::NOT_FOUND,
        LinkError::Busy(_) => StatusCode::TOO_MANY_REQUESTS,
    };
    (
        status,
        Json(ControlError {
            error: err.to_string(),
        }),
    )
        .into_response()
}

fn model_not_found(model_id: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(ControlError {
            error: format!("model {model_id:?} not found"),
        }),
    )
        .into_response()
}

fn download_error(err: DownloadError) -> Response {
    let status = match &err {
        DownloadError::AlreadyActive(_)
        | DownloadError::AlreadyPresent(_)
        | DownloadError::Busy(_)
        | DownloadError::InUse(_) => StatusCode::CONFLICT,
        DownloadError::Quota { .. } => StatusCode::INSUFFICIENT_STORAGE,
        DownloadError::InvalidManifest { .. } | DownloadError::UnknownSource(_) => {
            StatusCode::BAD_REQUEST
        }
        DownloadError::Io(_) | DownloadError::Json(_) | DownloadError::Http(_) => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    };
    (
        status,
        Json(ControlError {
            error: err.to_string(),
        }),
    )
        .into_response()
}

/// Require `Authorization: Bearer <pairing token>`.
pub(crate) fn authorize(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let expected = &state.pairing.identity().token;
    let provided = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    match provided {
        Some(token) if constant_time_eq(token, expected) => Ok(()),
        _ => Err(unauthorized()),
    }
}

#[cfg(test)]
mod tests {
    use bicycle_protocol::{pairing::PairingPayload, version::PROTOCOL_VERSION};

    use super::*;

    #[test]
    fn qr_svg_renders_modules() {
        let svg = qr_svg(r#"{"hello":"world"}"#);
        assert!(svg.starts_with("<svg"));
        assert!(svg.ends_with("</svg>"));
        assert!(svg.contains("<rect"));
    }

    #[test]
    fn advertise_host_precedence() {
        let mut config = crate::config::RouterConfig::default();
        config.bind = "0.0.0.0".into();
        config.advertise_host = Some("192.168.1.50".into());
        assert_eq!(advertise_host(&config), "192.168.1.50");

        config.advertise_host = None;
        config.bind = "10.0.0.2".into();
        assert_eq!(advertise_host(&config), "10.0.0.2");

        // Auto-detection always yields something dialable.
        config.bind = "0.0.0.0".into();
        assert!(!advertise_host(&config).is_empty());
    }

    #[test]
    fn pairing_payload_roundtrips_through_the_scanner() {
        let payload = PairingPayload {
            v: PROTOCOL_VERSION,
            router_id: "id".into(),
            router_name: "PC".into(),
            host: "192.168.1.10".into(),
            port: 8444,
            token: "a".repeat(64),
            fingerprint: None,
        };
        let qr = payload.to_qr_string();
        assert_eq!(PairingPayload::from_qr_string(&qr).unwrap(), payload);
        assert!(qr_svg(&qr).len() > 100);
    }

    fn log_dir(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "bicycle-desktop-logs-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn newest_log_file_picks_the_latest_rolling_file() {
        let dir = log_dir("newest");
        for name in [
            "router.2026-12-18",
            "router.2026-12-20",
            "router.2026-12-19",
            "notes.txt",
        ] {
            std::fs::write(dir.join(name), "x").unwrap();
        }
        let newest = newest_log_file(&dir, "router").unwrap();
        assert_eq!(newest.file_name().unwrap(), "router.2026-12-20");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn log_tail_parses_filters_and_limits() {
        let dir = log_dir("tail");
        let file = dir.join("router.2026-12-20");
        std::fs::write(
            &file,
            "2026-12-20T04:50:32.000000Z  INFO router started\n\
             2026-12-20T04:50:33.000000Z DEBUG hidden detail\n\
             2026-12-20T04:50:34.000000Z  WARN disk almost full\n\
             2026-12-20T04:50:35.000000Z ERROR worker failed\n",
        )
        .unwrap();

        let (lines, truncated) = read_log_tail(&file, 10, None).unwrap();
        assert_eq!(lines.len(), 4);
        assert!(!truncated);
        assert_eq!(lines[0].level, "INFO");
        assert_eq!(lines[0].message, "router started");

        // Minimum level: warn keeps warn and error.
        let (warn, _) = read_log_tail(&file, 10, Some("warn")).unwrap();
        assert_eq!(
            warn.iter()
                .map(|line| line.level.as_str())
                .collect::<Vec<_>>(),
            ["WARN", "ERROR"]
        );

        // Limits keep the newest lines and report the truncation.
        let (newest, truncated) = read_log_tail(&file, 2, None).unwrap();
        assert!(truncated);
        assert_eq!(newest.len(), 2);
        assert_eq!(newest[1].level, "ERROR");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
