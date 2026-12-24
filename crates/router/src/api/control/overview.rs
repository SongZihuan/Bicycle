//! `GET /control/overview` and overview view types.

use axum::{Json, extract::State, http::HeaderMap};
use serde::Serialize;

use bicycle_protocol::{
    manifest::ModelSource,
    v1::{self, RuntimeState},
    version::PROTOCOL_VERSION,
};

use crate::{
    api::{RouterError, auth::authorize},
    control::nodes::worker_link::SamplingPatch,
    state::AppState,
};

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
    /// Context size of the resident model reported in `DeviceStatus` (0 when unloaded).
    pub n_ctx: u32,
    /// Resolved inference parameters of the resident model, when reported.
    pub engine_params: Option<InferenceParamsView>,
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
    /// Default sampling parameters reported proactively at Hello time
    /// (overlaid with router-configured `sampling_overrides`).
    pub default_sampling: Option<SamplingParamsView>,
    /// Router-side per-device sampling defaults edited on the device page.
    pub sampling_overrides: Option<SamplingPatch>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SamplingParamsView {
    pub temperature: f32,
    pub top_p: f32,
    pub top_k: u32,
    pub repeat_penalty: f32,
    pub max_tokens: u32,
    /// 0 means a fresh random seed per request.
    pub seed: u64,
}

impl From<&v1::SamplingParams> for SamplingParamsView {
    fn from(s: &v1::SamplingParams) -> Self {
        Self {
            temperature: s.temperature,
            top_p: s.top_p,
            top_k: s.top_k,
            repeat_penalty: s.repeat_penalty,
            max_tokens: s.max_tokens,
            seed: s.seed,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct InferenceParamsView {
    pub n_ctx: u32,
    pub n_threads: u32,
    pub n_threads_batch: u32,
    pub kv_type: String,
    pub load_mode: String,
    pub n_gpu_layers: u32,
    pub n_batch: u32,
    pub n_ubatch: u32,
    pub auto_tune: bool,
}

impl From<&v1::InferenceParams> for InferenceParamsView {
    fn from(p: &v1::InferenceParams) -> Self {
        Self {
            n_ctx: p.n_ctx,
            n_threads: p.n_threads,
            n_threads_batch: p.n_threads_batch,
            kv_type: p.kv_type.clone(),
            load_mode: p.load_mode.clone(),
            n_gpu_layers: p.n_gpu_layers,
            n_batch: p.n_batch,
            n_ubatch: p.n_ubatch,
            auto_tune: p.auto_tune,
        }
    }
}

fn engine_params_view(status: Option<&v1::DeviceStatus>) -> Option<InferenceParamsView> {
    status
        .filter(|s| !s.active_model.is_empty())
        .and_then(|s| s.engine_params.as_ref())
        .map(InferenceParamsView::from)
}

fn effective_n_ctx(status: &v1::DeviceStatus) -> u32 {
    if status.n_ctx > 0 {
        status.n_ctx
    } else {
        status
            .engine_params
            .as_ref()
            .map(|params| params.n_ctx)
            .unwrap_or(0)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelView {
    pub id: String,
    pub display_name: String,
    /// `"chat"` or `"embedding"` (see `ModelManifest::model_type`).
    pub model_type: bicycle_protocol::manifest::ModelType,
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
) -> Result<Json<Overview>, RouterError> {
    authorize(&state, &headers)?;

    let statuses = state.workers.list().await;
    // Fetched before locking `registry` (a std mutex must not be held across await).
    let default_samplings = state.workers.default_samplings().await;
    let sampling_patches = state.workers.sampling_patches();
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
            n_ctx: status.map(effective_n_ctx).unwrap_or(0),
            engine_params: engine_params_view(status),
            last_addr: entry.last_addr.clone(),
            paired: true,
            last_seen: entry.last_seen.clone(),
            app_version: entry.app_version.clone(),
            default_model: entry.default_model.clone(),
            default_sampling: default_samplings
                .get(&entry.id)
                .map(SamplingParamsView::from),
            sampling_overrides: sampling_patches
                .get(&entry.id)
                .filter(|p| !p.is_empty())
                .cloned(),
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
                n_ctx: effective_n_ctx(status),
                engine_params: engine_params_view(Some(status)),
                last_addr: None,
                paired: false,
                last_seen: None,
                app_version: None,
                default_model: None,
                default_sampling: default_samplings
                    .get(&status.device_id)
                    .map(SamplingParamsView::from),
                sampling_overrides: sampling_patches
                    .get(&status.device_id)
                    .filter(|p| !p.is_empty())
                    .cloned(),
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
            model_type: m.model_type,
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
