//! JNI entry points used by the Android foreground service.
//!
//! The service passes one JSON config to [`start`], which spins up a
//! [`Session`] on a shared Tokio runtime and returns a handle. The session
//! owns the worker engine: llama.cpp in-process on Android (`:llm` process
//! isolation is a later step), or a mock when no model directory is given.
//!
//! Symbols follow the JNI naming convention for `dev.bicycle.app.NativeWorker`:
//! `Java_dev_bicycle_app_NativeWorker_<method>`.

use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc, LazyLock, Mutex, OnceLock,
        atomic::{AtomicI64, Ordering},
    },
};

use bicycle_protocol::v1::{
    Backend, InferenceParams, ModelWanted, RepoListRequest, RepoModels, SyncPhase, SyncProgress,
    WorkerMessage, worker_message,
};
use bicycle_worker_core::{
    engine::{Engine, MockEngine},
    runner::RunnerHandle,
    session::{
        DeleteModelError, DeviceFacts, DeviceProfile, DeviceStatusHandle, LinkStatus, ModelAdmin,
        RepoModelsState, Session, SessionConfig, SyncController, delete_model_from_disk,
    },
    sync::ProgressSink,
};
use bicycle_worker_llama::LlamaEngine;
use jni::{
    JNIEnv,
    objects::{JClass, JObject, JString},
    sys::{jfloat, jint, jlong, jstring},
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

mod engine_service;
pub mod remote_engine;
mod wire;

use remote_engine::RemoteEngine;

/// One running worker session, addressed by handle from Kotlin.
pub struct Running {
    pub task: tokio::task::JoinHandle<()>,
    endpoint: String,
    device_id: String,
    /// Latest model-sync progress, polled by `status()` (notification bar).
    sync: Arc<Mutex<Option<SyncProgress>>>,
    /// Every `SyncProgress` frame since the last `status()` poll, so a fast
    /// terminal frame or a second model's failure is never lost between ticks.
    sync_events: Arc<Mutex<Vec<SyncProgress>>>,
    /// Latest repository listing pushed by the router.
    repo: RepoModelsState,
    /// Queue of frames from the UI (repository listing, `ModelWanted`).
    commands: mpsc::Sender<WorkerMessage>,
    /// Whether the gRPC session is currently established.
    link: LinkStatus,
    /// Local model deletion for the app's model page.
    model_admin: ModelAdmin,
    /// Live device facts (battery, temperature, memory, disk) reported to the
    /// router through `DeviceStatus`.
    status: DeviceStatusHandle,
    /// Runner state shared with `DeviceStatus` reporting.
    runner: RunnerHandle,
    /// Pauses the in-flight model sync (partial file kept for resume).
    sync_control: SyncController,
}

pub static HANDLES: LazyLock<Mutex<HashMap<i64, Running>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_HANDLE: AtomicI64 = AtomicI64::new(1);
static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
static TRACING: OnceLock<()> = OnceLock::new();

fn runtime() -> &'static tokio::runtime::Runtime {
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("bicycle-worker")
            .build()
            .expect("tokio runtime")
    })
}

fn init_tracing() {
    TRACING.get_or_init(|| {
        use tracing_subscriber::{layer::SubscriberExt as _, util::SubscriberInitExt as _};
        // stdout/stderr are captured by logcat on Android; the capture layer
        // additionally feeds the in-app log page.
        let _ = tracing_subscriber::registry()
            .with(tracing_subscriber::filter::LevelFilter::INFO)
            .with(tracing_subscriber::fmt::layer())
            .with(AppLogLayer)
            .try_init();
    });
}

// ---------------------------------------------------------------------------
// Rust logs -> in-app log page
// ---------------------------------------------------------------------------

/// Entries kept between drains; the log page rings at 500 anyway.
const LOG_CAPTURE_CAPACITY: usize = 256;

/// One tracing event captured for Kotlin.
#[derive(Debug, serde::Serialize)]
struct CapturedLog {
    level: &'static str,
    target: String,
    message: String,
}

/// Bounded buffer between tracing (any thread) and the Kotlin log page.
/// Kotlin drains it from the foreground service ticker, so no JVM call is
/// ever made from a Rust thread.
static LOG_BUFFER: LazyLock<Mutex<VecDeque<CapturedLog>>> =
    LazyLock::new(|| Mutex::new(VecDeque::new()));

/// Collects the formatted message plus structured fields of one event.
struct MessageVisitor<'a>(&'a mut String);

impl tracing::field::Visit for MessageVisitor<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write as _;
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        } else {
            let _ = write!(self.0, " {}={:?}", field.name(), value);
        }
    }
}

/// Mirrors INFO/WARN/ERROR events into [`LOG_BUFFER`]; DEBUG/TRACE stay on
/// logcat because the log page has no level for them.
struct AppLogLayer;

/// Writes one line into logcat (`adb logcat -s BicycleRust`).
///
/// An app process's stdout/stderr are discarded by Android, so without this
/// the Rust `tracing` output never reaches the host.
fn logcat(level: &tracing::Level, target: &str, message: &str) {
    #[cfg(target_os = "android")]
    {
        use std::ffi::CString;

        #[link(name = "log")]
        unsafe extern "C" {
            fn __android_log_write(
                prio: i32,
                tag: *const std::ffi::c_char,
                text: *const std::ffi::c_char,
            ) -> i32;
        }

        // android/log.h priorities.
        let priority = match *level {
            tracing::Level::ERROR => 6,
            tracing::Level::WARN => 5,
            tracing::Level::INFO => 4,
            tracing::Level::DEBUG => 3,
            tracing::Level::TRACE => 2,
        };
        let Ok(tag) = CString::new("BicycleRust") else {
            return;
        };
        let line = format!("{target}: {message}").replace('\0', " ");
        let Ok(line) = CString::new(line) else {
            return;
        };
        // SAFETY: both strings are valid NUL-terminated C strings that live
        // for the duration of the call.
        unsafe {
            __android_log_write(priority, tag.as_ptr(), line.as_ptr());
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (level, target, message);
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for AppLogLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let metadata = event.metadata();
        let mut message = String::new();
        event.record(&mut MessageVisitor(&mut message));
        // The page shows one line per entry.
        let message = message.replace('\n', " ");
        logcat(metadata.level(), metadata.target(), &message);

        let level = match *metadata.level() {
            tracing::Level::ERROR => "ERROR",
            tracing::Level::WARN => "WARN",
            tracing::Level::INFO => "INFO",
            _ => return,
        };
        let mut buffer = LOG_BUFFER.lock().expect("log buffer poisoned");
        if buffer.len() >= LOG_CAPTURE_CAPACITY {
            buffer.pop_front();
        }
        buffer.push_back(CapturedLog {
            level,
            target: metadata.target().to_owned(),
            message,
        });
    }
}

/// `drainLogs(): String` - JSON array of captured tracing events since the
/// last call, consumed by `AppLog` on the 日志 page.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_bicycle_app_NativeWorker_drainLogs(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    let logs: Vec<CapturedLog> = {
        let mut buffer = LOG_BUFFER.lock().expect("log buffer poisoned");
        buffer.drain(..).collect()
    };
    let json = serde_json::to_string(&logs).unwrap_or_else(|_| "[]".into());
    match env.new_string(json) {
        Ok(string) => string.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Config passed from Kotlin (see `WorkerService`).
#[derive(Debug, Deserialize)]
pub struct StartConfig {
    endpoint: String,
    device_id: String,
    #[serde(default)]
    device_token: String,
    #[serde(default)]
    pairing_secret: String,
    /// Endpoint adopted from LAN discovery (the router may ask its console
    /// to approve the first pairing).
    #[serde(default)]
    discovered: bool,
    /// Ask the router to pair without a secret (console confirmation).
    #[serde(default)]
    pair_request: bool,
    #[serde(default)]
    tls_fingerprint: Option<String>,
    #[serde(default = "default_client_name")]
    client_name: String,
    #[serde(default)]
    model_dir: String,
    /// Where the router-issued device token is written after pairing.
    #[serde(default)]
    device_token_file: String,
    #[serde(default)]
    quota_bytes: u64,
    #[serde(default)]
    installed_models: Vec<String>,
    /// Battery level reported in `DeviceStatus`.
    #[serde(default = "default_battery_percent")]
    battery_percent: u32,
    /// Device temperature in Celsius, when the platform knows it.
    #[serde(default = "default_temp_c")]
    temp_c: f32,
    /// Device identity reported in `Hello.caps` (see Kotlin `DeviceInfo`).
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub os_version: String,
    #[serde(default)]
    pub device_model: String,
    #[serde(default)]
    pub manufacturer: String,
    #[serde(default)]
    pub app_version: String,
    #[serde(default)]
    pub cpu_abi: String,
    /// Free RAM/disk at start-up, bytes.
    #[serde(default)]
    pub ram_free_bytes: u64,
    #[serde(default)]
    pub disk_free_bytes: u64,
    /// Largest context the device can hold.
    #[serde(default)]
    pub max_context: u32,
    /// llama.cpp build string, when the app knows it.
    #[serde(default)]
    llama_cpp_build: String,
    /// Compute backend: `cpu`, `vulkan`, `metal`, `qnn` or `coreml`.
    #[serde(default)]
    pub backend: String,
    /// The app's chosen default model, reported to the router in `Hello`.
    #[serde(default)]
    pub default_model: String,
    /// Use the deterministic mock engine (UI development without a model).
    #[serde(default)]
    mock: bool,
}

pub fn parse_backend(value: &str) -> Backend {
    match value.to_ascii_lowercase().as_str() {
        "vulkan" => Backend::Vulkan,
        "metal" => Backend::Metal,
        "qnn" => Backend::Qnn,
        "coreml" => Backend::Coreml,
        "gpu" => Backend::Vulkan,
        _ => Backend::Cpu,
    }
}

fn default_battery_percent() -> u32 {
    100
}

fn default_temp_c() -> f32 {
    30.0
}

fn default_client_name() -> String {
    "Android".to_owned()
}

#[derive(Debug, Serialize)]
struct HandleStatus {
    running: bool,
    /// Whether the gRPC session to the router is currently established.
    online: bool,
    /// Why the last connect/reconnect attempt failed; empty once online.
    link_error: String,
    /// Consecutive failed attempts since the last successful handshake.
    failed_attempts: u32,
    /// Milliseconds until the next automatic reconnect attempt (0 = none).
    retry_in_ms: u64,
    endpoint: Option<String>,
    device_id: Option<String>,
    /// Latest model-sync progress; absent until the router pushes a model.
    #[serde(skip_serializing_if = "Option::is_none")]
    sync: Option<SyncStatus>,
    /// Ordered progress events since the last status poll.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    sync_events: Vec<SyncStatus>,
    /// Latest repository listing; absent until the UI asks for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<RepoStatus>,
}

/// JSON-friendly projection of [`RepoModels`] (prost types have no serde).
#[derive(Debug, Serialize)]
pub struct RepoStatus {
    models: Vec<RepoModelStatus>,
    error: String,
}

#[derive(Debug, Serialize)]
struct RepoModelStatus {
    id: String,
    display_name: String,
    quant: String,
    size_bytes: u64,
    n_ctx_max: u32,
    n_ctx_default: u32,
    downloaded: bool,
    installed: bool,
    download_state: String,
    download_error: String,
    /// Manifest sources the PC can fetch the weights from, by priority.
    sources: Vec<ModelSourceStatus>,
    file: String,
    sha256: String,
    pc_received_bytes: u64,
}

#[derive(Debug, Serialize)]
struct ModelSourceStatus {
    kind: String,
    url: String,
    priority: u32,
}

impl RepoStatus {
    pub fn from_models(repo: &RepoModels) -> Self {
        Self {
            models: repo
                .models
                .iter()
                .map(|model| RepoModelStatus {
                    id: model.id.clone(),
                    display_name: model.display_name.clone(),
                    quant: model.quant.clone(),
                    size_bytes: model.size_bytes,
                    n_ctx_max: model.n_ctx_max,
                    n_ctx_default: model.n_ctx_default,
                    downloaded: model.downloaded,
                    installed: model.installed,
                    download_state: model.download_state.clone(),
                    download_error: model.download_error.clone(),
                    sources: model
                        .sources
                        .iter()
                        .map(|source| ModelSourceStatus {
                            kind: source.kind.clone(),
                            url: source.url.clone(),
                            priority: source.priority,
                        })
                        .collect(),
                    file: model.file.clone(),
                    sha256: model.sha256.clone(),
                    pc_received_bytes: model.pc_received_bytes,
                })
                .collect(),
            error: repo.error.clone(),
        }
    }
}

/// JSON-friendly projection of [`SyncProgress`] (prost types have no serde).
#[derive(Debug, Serialize)]
struct SyncStatus {
    model_id: String,
    received_bytes: u64,
    total_bytes: u64,
    phase: &'static str,
    error: String,
    /// URL the download comes from (router file server or mirror).
    url: String,
}

impl SyncStatus {
    fn from_progress(progress: &SyncProgress) -> Self {
        Self {
            model_id: progress.model_id.clone(),
            received_bytes: progress.received_bytes,
            total_bytes: progress.total_bytes,
            phase: phase_name(progress.phase),
            error: progress.error.clone(),
            url: progress.url.clone(),
        }
    }
}

fn phase_name(phase: i32) -> &'static str {
    match SyncPhase::try_from(phase) {
        Ok(SyncPhase::Downloading) => "downloading",
        Ok(SyncPhase::Verifying) => "verifying",
        Ok(SyncPhase::Done) => "done",
        Ok(SyncPhase::Failed) => "failed",
        _ => "unspecified",
    }
}

pub fn start(json: &str) -> Result<i64, String> {
    start_with_engine(json, None)
}

fn start_with_engine(json: &str, engine: Option<Box<dyn Engine>>) -> Result<i64, String> {
    init_tracing();
    let config: StartConfig =
        serde_json::from_str(json).map_err(|err| format!("invalid config: {err}"))?;

    let mock = config.mock || config.model_dir.is_empty();
    let engine: Box<dyn Engine> = match engine {
        Some(engine) => engine,
        None if mock => {
            tracing::warn!("starting with the mock engine; inference will be fake");
            Box::new(MockEngine::default())
        }
        None => Box::new(LlamaEngine::new(&config.model_dir)),
    };

    // The app normally sends a name; fall back to the market model so a bare
    // config still registers something recognizable.
    let client_name = if config.client_name.trim().is_empty() {
        let model = config.device_model.trim();
        if model.is_empty() {
            "Android".to_owned()
        } else {
            model.to_owned()
        }
    } else {
        config.client_name.clone()
    };
    let mut session_config = SessionConfig::new(
        config.endpoint.clone(),
        config.device_id.clone(),
        config.device_token.clone(),
        client_name,
    );
    session_config.device = DeviceProfile {
        platform: config.platform.clone(),
        os_version: config.os_version.clone(),
        device_model: config.device_model.clone(),
        manufacturer: config.manufacturer.clone(),
        app_version: config.app_version.clone(),
        cpu_abi: config.cpu_abi.clone(),
    };
    session_config.ram_free_bytes = config.ram_free_bytes;
    session_config.disk_free_bytes = config.disk_free_bytes;
    session_config.backend = parse_backend(&config.backend);
    session_config.max_context = config.max_context;
    session_config.llama_cpp_build = config.llama_cpp_build.clone();
    session_config.pairing_secret = config.pairing_secret;
    session_config.discovered = config.discovered;
    session_config.pair_request = config.pair_request;
    session_config.tls_fingerprint = config.tls_fingerprint;
    session_config.installed_models = config.installed_models;
    session_config.model_dir = PathBuf::from(&config.model_dir);
    session_config.device_token_file =
        (!config.device_token_file.is_empty()).then(|| PathBuf::from(&config.device_token_file));
    session_config.quota_bytes = config.quota_bytes;
    session_config.default_model = config.default_model;
    session_config.battery_percent = config.battery_percent;
    session_config.temp_c = config.temp_c;
    // A phone loses Wi-Fi constantly; keep retrying until the service stops.
    session_config.reconnect = true;

    // Model downloads run on the Rust side; mirror their progress so the
    // foreground notification can show a progress bar.
    let sync_state: Arc<Mutex<Option<SyncProgress>>> = Arc::new(Mutex::new(None));
    let sync_events: Arc<Mutex<Vec<SyncProgress>>> = Arc::new(Mutex::new(Vec::new()));
    session_config.sync_progress = {
        let state = sync_state.clone();
        let events = sync_events.clone();
        ProgressSink::new(move |progress| {
            *state.lock().expect("sync state poisoned") = Some(progress.clone());
            let mut buf = events.lock().expect("sync events poisoned");
            // Bound memory when the UI stops polling; terminal frames matter
            // most, so drop the oldest on overflow.
            if buf.len() >= 256 {
                buf.drain(..64);
            }
            buf.push(progress.clone());
        })
    };
    let session = Session::new(session_config, engine);
    let link = session.link_status();
    let repo = session.repo_models_state();
    let commands = session.command_sender();
    let model_admin = session.model_admin();
    let status = session.device_status_handle();
    let runner = session.runner.clone();
    let sync_control = session.sync_controller();

    let endpoint = config.endpoint;
    let device_id = config.device_id;
    let task = runtime().spawn(async move {
        match session.run().await {
            Ok(()) => tracing::info!("worker session ended"),
            Err(err) => tracing::error!(%err, "worker session failed"),
        }
    });

    let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    HANDLES.lock().expect("handles poisoned").insert(
        handle,
        Running {
            task,
            endpoint,
            device_id,
            sync: sync_state,
            sync_events,
            repo,
            commands,
            link,
            model_admin,
            status,
            runner,
            sync_control,
        },
    );
    Ok(handle)
}

/// `start(configJson: String): Long` - 0 on failure (an exception is thrown).
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_bicycle_app_NativeWorker_start(
    mut env: JNIEnv,
    _class: JClass,
    config: JString,
) -> jlong {
    let json: String = match env.get_string(&config) {
        Ok(value) => value.into(),
        Err(err) => {
            let _ = env.throw_new("java/lang/IllegalArgumentException", err.to_string());
            return 0;
        }
    };
    match start(&json) {
        Ok(handle) => handle,
        Err(err) => {
            tracing::error!(%err, "worker start failed");
            let _ = env.throw_new("java/lang/IllegalStateException", err);
            0
        }
    }
}

/// `startRemote(configJson: String, bridge: LlmBridge): Long` - the engine runs
/// in the `:llm` process and is reached through the AIDL bridge.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_bicycle_app_NativeWorker_startRemote(
    mut env: JNIEnv,
    _class: JClass,
    config: JString,
    bridge: JObject,
) -> jlong {
    let json: String = match env.get_string(&config) {
        Ok(value) => value.into(),
        Err(err) => {
            let _ = env.throw_new("java/lang/IllegalArgumentException", err.to_string());
            return 0;
        }
    };
    let engine = match RemoteEngine::new(&mut env, &bridge) {
        Ok(engine) => engine,
        Err(err) => {
            let _ = env.throw_new("java/lang/IllegalStateException", err.to_string());
            return 0;
        }
    };
    match start_with_engine(&json, Some(Box::new(engine))) {
        Ok(handle) => handle,
        Err(err) => {
            tracing::error!(%err, "remote worker start failed");
            let _ = env.throw_new("java/lang/IllegalStateException", err);
            0
        }
    }
}

/// `parsePairing(payloadJson: String): String` - validates a scanned QR
/// payload with the protocol rules and returns it normalized. Throws
/// `IllegalArgumentException` when the payload is invalid.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_bicycle_app_NativeWorker_parsePairing(
    mut env: JNIEnv,
    _class: JClass,
    payload: JString,
) -> jstring {
    let text: String = match env.get_string(&payload) {
        Ok(value) => value.into(),
        Err(err) => {
            let _ = env.throw_new("java/lang/IllegalArgumentException", err.to_string());
            return std::ptr::null_mut();
        }
    };
    match bicycle_protocol::pairing::PairingPayload::from_qr_string(&text) {
        Ok(payload) => match serde_json::to_string(&payload) {
            Ok(json) => match env.new_string(json) {
                Ok(value) => value.into_raw(),
                Err(_) => std::ptr::null_mut(),
            },
            Err(err) => {
                let _ = env.throw_new("java/lang/IllegalStateException", err.to_string());
                std::ptr::null_mut()
            }
        },
        Err(err) => {
            let _ = env.throw_new("java/lang/IllegalArgumentException", err.to_string());
            std::ptr::null_mut()
        }
    }
}

/// `stop(handle: Long)` - cancels the session; unknown handles are a no-op.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_bicycle_app_NativeWorker_stop(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    if let Some(running) = HANDLES.lock().expect("handles poisoned").remove(&handle) {
        running.task.abort();
        tracing::info!(handle, "worker session stopped");
    }
}

/// `status(handle: Long): String` - JSON snapshot of the handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_bicycle_app_NativeWorker_status(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    let status = {
        let handles = HANDLES.lock().expect("handles poisoned");
        match handles.get(&handle) {
            Some(running) => {
                let link = running.link.snapshot();
                let now = bicycle_protocol::time::now_unix_ms().max(0) as u64;
                HandleStatus {
                    running: !running.task.is_finished(),
                    online: link.online,
                    link_error: link.last_error,
                    failed_attempts: link.failed_attempts,
                    retry_in_ms: link.retry_at_unix_ms.saturating_sub(now),
                    endpoint: Some(running.endpoint.clone()),
                    device_id: Some(running.device_id.clone()),
                    sync: running
                        .sync
                        .lock()
                        .expect("sync state poisoned")
                        .as_ref()
                        .map(SyncStatus::from_progress),
                    sync_events: std::mem::take(
                        &mut *running.sync_events.lock().expect("sync events poisoned"),
                    )
                    .iter()
                    .map(SyncStatus::from_progress)
                    .collect(),
                    repo: running.repo.get().as_ref().map(RepoStatus::from_models),
                }
            }
            None => HandleStatus {
                running: false,
                online: false,
                link_error: String::new(),
                failed_attempts: 0,
                retry_in_ms: 0,
                endpoint: None,
                device_id: None,
                sync: None,
                sync_events: Vec::new(),
                repo: None,
            },
        }
    };
    let json = serde_json::to_string(&status).unwrap_or_else(|_| "{}".into());
    match env.new_string(json) {
        Ok(string) => string.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// `updateFacts(handle: Long, batteryPercent: Int, tempC: Float,
/// ramFreeBytes: Long, diskFreeBytes: Long)` - feeds live device facts to the
/// status reporter. The router only receives a frame when the values changed
/// enough to matter; unknown handles are a no-op.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_bicycle_app_NativeWorker_updateFacts(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
    battery_percent: jint,
    temp_c: jfloat,
    ram_free_bytes: jlong,
    disk_free_bytes: jlong,
) {
    let status = HANDLES
        .lock()
        .expect("handles poisoned")
        .get(&handle)
        .map(|running| running.status.clone());
    if let Some(status) = status {
        status.update_facts(DeviceFacts {
            battery_percent: battery_percent.clamp(0, 100) as u32,
            temp_c,
            ram_free_bytes: ram_free_bytes.max(0) as u64,
            disk_free_bytes: disk_free_bytes.max(0) as u64,
        });
    }
}

/// Parses the `resolvedConfig()` JSON from the `:llm` engine into
/// `InferenceParams`. Returns `None` for empty or invalid JSON.
pub(crate) fn parse_inference_params(json: &str) -> Option<InferenceParams> {
    if json.trim().is_empty() {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    if !value.is_object() {
        return None;
    }
    let u32_field = |key: &str| {
        value[key]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0)
    };
    Some(InferenceParams {
        n_ctx: u32_field("n_ctx"),
        n_threads: u32_field("n_threads"),
        n_threads_batch: u32_field("n_threads_batch"),
        kv_type: value["kv_type"].as_str().unwrap_or_default().to_owned(),
        load_mode: value["load_mode"].as_str().unwrap_or_default().to_owned(),
        n_gpu_layers: u32_field("n_gpu_layers"),
        n_batch: u32_field("n_batch"),
        n_ubatch: u32_field("n_ubatch"),
        auto_tune: value["auto"].as_bool().unwrap_or(false),
    })
}

/// `reportEngineState(handle: Long, modelId: String, engineConfigJson: String)` -
/// adopts a model loaded or switched directly through `LlmBridge` (startup
/// preload, manual switch on the Models page, `:llm` recovery) into the Rust
/// runner and immediately pushes a `DeviceStatus` (active model, runtime
/// state, context size and resolved inference parameters) to the router when
/// online.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_bicycle_app_NativeWorker_reportEngineState(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    model_id: JString,
    engine_config_json: JString,
) {
    let model_id: String = env
        .get_string(&model_id)
        .map(Into::into)
        .unwrap_or_default();
    let config_json: String = env
        .get_string(&engine_config_json)
        .map(Into::into)
        .unwrap_or_default();
    let active_model = (!model_id.is_empty()).then_some(model_id);
    let params = if active_model.is_some() {
        parse_inference_params(&config_json)
    } else {
        None
    };
    let runner = HANDLES
        .lock()
        .expect("handles poisoned")
        .get(&handle)
        .map(|running| running.runner.clone());
    if let Some(runner) = runner {
        runner.observe_engine(active_model, params);
    }
}

/// `listRepoModels(handle: Long)` - ask the router for its model repository.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_bicycle_app_NativeWorker_listRepoModels(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    let handles = HANDLES.lock().expect("handles poisoned");
    if let Some(running) = handles.get(&handle) {
        let _ = running.commands.try_send(WorkerMessage::session(
            worker_message::Body::RepoListRequest(RepoListRequest {}),
        ));
    }
}

/// `wantModel(handle: Long, modelId: String): Int` - 1 when `ModelWanted` was
/// queued to the session channel, 0 when the handle is gone or the queue is full
/// (the caller keeps the task queued and retries rather than losing it).
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_bicycle_app_NativeWorker_wantModel(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    model_id: JString,
) -> jint {
    let model_id: String = match env.get_string(&model_id) {
        Ok(value) => value.into(),
        Err(_) => return 0,
    };
    if model_id.trim().is_empty() {
        return 0;
    }
    let handles = HANDLES.lock().expect("handles poisoned");
    if let Some(running) = handles.get(&handle) {
        let msg =
            WorkerMessage::session(worker_message::Body::ModelWanted(ModelWanted { model_id }));
        return match running.commands.try_send(msg) {
            Ok(()) => 1,
            Err(err) => {
                tracing::warn!(%err, "could not enqueue ModelWanted");
                0
            }
        };
    }
    0
}

/// `cancelSync(handle: Long): String` - pause the in-flight model sync.
///
/// Returns the model id that was syncing (empty when nothing was). The
/// `.part` download is kept, so requesting the model again resumes it.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_bicycle_app_NativeWorker_cancelSync(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    let model = HANDLES
        .lock()
        .expect("handles poisoned")
        .get(&handle)
        .and_then(|running| running.sync_control.cancel_active())
        .unwrap_or_default();
    new_jstring(&mut env, model)
}

/// JSON outcome of a local model delete, parsed by Kotlin.
#[derive(Debug, Serialize)]
struct DeleteStatus {
    ok: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    code: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    message: String,
}

fn delete_error_code(err: &DeleteModelError) -> &'static str {
    match err {
        DeleteModelError::InvalidId => "invalid_id",
        DeleteModelError::Active => "model_active",
        DeleteModelError::Syncing => "model_syncing",
        DeleteModelError::NoStore => "no_store",
        DeleteModelError::Io(_) => "io_error",
    }
}

fn delete_result_json(result: Result<(), DeleteModelError>) -> String {
    match result {
        Ok(()) => r#"{"ok":true}"#.to_owned(),
        Err(err) => serde_json::to_string(&DeleteStatus {
            ok: false,
            code: delete_error_code(&err).to_owned(),
            message: err.to_string(),
        })
        .unwrap_or_else(|_| {
            r#"{"ok":false,"code":"io_error","message":"delete failed"}"#.to_owned()
        }),
    }
}

fn not_running_json() -> String {
    r#"{"ok":false,"code":"not_running","message":"worker session is not running"}"#.to_owned()
}

/// Delete a model through a running session (active/sync checks apply).
pub fn delete_model_for_handle(handle: i64, model_id: &str) -> String {
    let admin = HANDLES
        .lock()
        .expect("handles poisoned")
        .get(&handle)
        .map(|running| running.model_admin.clone());
    let Some(admin) = admin else {
        return not_running_json();
    };
    let result = runtime().block_on(async {
        let deleted = admin.delete_model(model_id).await;
        if deleted.is_ok() {
            admin.publish_status();
        }
        deleted
    });
    delete_result_json(result)
}

/// Delete a model directly on disk when no session is running.
pub fn delete_model_from_dir(model_dir: &str, model_id: &str) -> String {
    let result = runtime().block_on(delete_model_from_disk(PathBuf::from(model_dir), model_id));
    delete_result_json(result)
}

fn new_jstring(env: &mut JNIEnv, text: String) -> jstring {
    match env.new_string(text) {
        Ok(value) => value.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// `deleteModel(handle: Long, modelId: String): String` - deletes a local
/// model through the running session. Returns `{"ok":true}` or
/// `{"ok":false,"code","message"}`. Blocking disk IO: call off the main thread.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_bicycle_app_NativeWorker_deleteModel(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    model_id: JString,
) -> jstring {
    let model_id: String = match env.get_string(&model_id) {
        Ok(value) => value.into(),
        Err(_) => {
            return new_jstring(
                &mut env,
                delete_result_json(Err(DeleteModelError::InvalidId)),
            );
        }
    };
    let json = delete_model_for_handle(handle, &model_id);
    new_jstring(&mut env, json)
}

/// `deleteModelAt(modelDir: String, modelId: String): String` - deletes a
/// model's files and store record while the worker service is stopped.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_bicycle_app_NativeWorker_deleteModelAt(
    mut env: JNIEnv,
    _class: JClass,
    model_dir: JString,
    model_id: JString,
) -> jstring {
    let model_dir: String = match env.get_string(&model_dir) {
        Ok(value) => value.into(),
        Err(_) => {
            return new_jstring(
                &mut env,
                delete_result_json(Err(DeleteModelError::InvalidId)),
            );
        }
    };
    let model_id: String = match env.get_string(&model_id) {
        Ok(value) => value.into(),
        Err(_) => {
            return new_jstring(
                &mut env,
                delete_result_json(Err(DeleteModelError::InvalidId)),
            );
        }
    };
    let json = delete_model_from_dir(&model_dir, &model_id);
    new_jstring(&mut env, json)
}

/// `protocolVersion(): Int` - wire protocol version this build speaks, so
/// discovery can flag a router that expects another one before connecting.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_bicycle_app_NativeWorker_protocolVersion(
    _env: JNIEnv,
    _class: JClass,
) -> jint {
    bicycle_protocol::version::PROTOCOL_VERSION as jint
}

/// `version(): String` - worker crate version, shown in the UI.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_bicycle_app_NativeWorker_version(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    let version = format!(
        "bicycle-worker {} (protocol v{})",
        env!("CARGO_PKG_VERSION"),
        bicycle_protocol::PROTOCOL_VERSION
    );
    match env.new_string(version) {
        Ok(string) => string.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bicycle_protocol::v1::{Backend, RepoModels};
    use bicycle_worker_core::store::ModelStore;
    use std::path::PathBuf;

    #[test]
    fn start_rejects_invalid_json() {
        assert!(start("not json").is_err());
    }

    #[test]
    fn start_config_parses_the_device_registration_fields() {
        // Keep these names in sync with `DeviceInfo.collect` in Kotlin.
        let json = r#"{
            "endpoint": "http://127.0.0.1:1",
            "device_id": "phone-1",
            "client_name": "Pixel 8",
            "platform": "android",
            "os_version": "Android 14 (SDK 34)",
            "device_model": "Pixel 8",
            "manufacturer": "Google",
            "app_version": "0.1.0 (1)",
            "cpu_abi": "arm64-v8a",
            "ram_free_bytes": 1073741824,
            "disk_free_bytes": 2147483648,
            "max_context": 8192,
            "llama_cpp_build": "b6000",
            "backend": "vulkan",
            "default_model": "qwen2.5-7b"
        }"#;
        let config: StartConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.platform, "android");
        assert_eq!(config.os_version, "Android 14 (SDK 34)");
        assert_eq!(config.device_model, "Pixel 8");
        assert_eq!(config.manufacturer, "Google");
        assert_eq!(config.app_version, "0.1.0 (1)");
        assert_eq!(config.cpu_abi, "arm64-v8a");
        assert_eq!(config.ram_free_bytes, 1 << 30);
        assert_eq!(config.disk_free_bytes, 2 << 30);
        assert_eq!(config.max_context, 8192);
        assert_eq!(config.default_model, "qwen2.5-7b");
        assert_eq!(parse_backend(&config.backend), Backend::Vulkan);
        assert_eq!(parse_backend("cpu"), Backend::Cpu);
        assert_eq!(parse_backend("unknown"), Backend::Cpu);
    }

    #[test]
    fn repo_status_json_carries_sources() {
        use bicycle_protocol::v1::{ModelSource, RepoModel};

        let repo = RepoModels {
            models: vec![RepoModel {
                id: "m1".into(),
                display_name: "Model 1".into(),
                quant: "Q4_K_M".into(),
                size_bytes: 10,
                n_ctx_max: 4096,
                n_ctx_default: 2048,
                downloaded: true,
                installed: false,
                download_state: "done".into(),
                download_error: String::new(),
                sources: vec![ModelSource {
                    kind: "hf".into(),
                    url: "https://example.com/m1.gguf".into(),
                    priority: 1,
                }],
                file: "m1.gguf".into(),
                sha256: String::new(),
                pc_received_bytes: 0,
            }],
            error: String::new(),
        };
        let json = serde_json::to_value(RepoStatus::from_models(&repo)).unwrap();
        assert_eq!(json["models"][0]["id"], "m1");
        assert_eq!(json["models"][0]["downloaded"], true);
        assert_eq!(json["models"][0]["sources"][0]["kind"], "hf");
        assert_eq!(json["models"][0]["sources"][0]["priority"], 1);
    }

    fn temp_store(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("bicycle-jni-delete-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = ModelStore::open(dir.clone(), 1 << 30).unwrap();
        store.begin_sync("m1", 3, 1).unwrap();
        store.finish_sync("m1", 1).unwrap();
        store.set_active(Some("m1")).unwrap();
        store.save().unwrap();
        std::fs::create_dir_all(dir.join("m1")).unwrap();
        std::fs::write(dir.join("m1").join("model.gguf"), b"abc").unwrap();
        dir
    }

    #[test]
    fn offline_delete_removes_files_and_state() {
        let dir = temp_store("offline");
        let json = delete_model_from_dir(dir.to_str().unwrap(), "m1");
        assert!(json.contains("\"ok\":true"), "{json}");
        assert!(!dir.join("m1").exists());
        let reopened = ModelStore::open(dir.clone(), 1 << 30).unwrap();
        assert!(reopened.get("m1").is_none());
        assert_eq!(reopened.active_model(), None);

        let bad = delete_model_from_dir(dir.to_str().unwrap(), "../escape");
        assert!(bad.contains("\"invalid_id\""), "{bad}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn delete_through_a_running_handle_reports_status() {
        let dir = temp_store("handle");
        let config = serde_json::json!({
            "endpoint": "http://127.0.0.1:1",
            "device_id": "phone-1",
            "model_dir": dir.to_str().unwrap(),
            "quota_bytes": 1 << 30,
            "mock": true,
        });
        let handle = start(&config.to_string()).unwrap();
        let json = delete_model_for_handle(handle, "m1");
        assert!(json.contains("\"ok\":true"), "{json}");
        assert!(!dir.join("m1").exists());
        assert!(
            serde_json::from_str::<serde_json::Value>(&delete_model_for_handle(999_999, "m1"))
                .unwrap()["code"]
                == "not_running"
        );
        if let Some(running) = HANDLES.lock().unwrap().remove(&handle) {
            running.task.abort();
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn parse_engine_params_reads_resolved_json() {
        let params = parse_inference_params(
            r#"{"model_id":"m1","auto":true,"n_ctx":8192,"kv_type":"q8_0","load_mode":"mlock","n_gpu_layers":0,"n_threads":6,"n_threads_batch":8,"n_batch":512,"n_ubatch":128}"#,
        )
        .expect("valid params");
        assert_eq!(params.n_ctx, 8192);
        assert_eq!(params.n_threads, 6);
        assert_eq!(params.n_threads_batch, 8);
        assert_eq!(params.kv_type, "q8_0");
        assert_eq!(params.load_mode, "mlock");
        assert!(params.auto_tune);

        assert!(parse_inference_params("").is_none());
        assert!(parse_inference_params("not json").is_none());
        assert!(parse_inference_params("[1,2]").is_none());
    }
}
