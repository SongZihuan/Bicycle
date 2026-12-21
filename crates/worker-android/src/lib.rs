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
    Backend, ModelWanted, RepoListRequest, RepoModels, SyncPhase, SyncProgress, WorkerMessage,
    worker_message,
};
use bicycle_worker_core::{
    engine::{Engine, MockEngine},
    session::{DeviceProfile, LinkStatus, RepoModelsState, Session, SessionConfig},
    sync::ProgressSink,
};
use bicycle_worker_llama::LlamaEngine;
use jni::{
    JNIEnv,
    objects::{JClass, JObject, JString},
    sys::{jint, jlong, jstring},
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

mod engine_service;
mod remote_engine;
mod wire;

use remote_engine::RemoteEngine;

/// One running worker session, addressed by handle from Kotlin.
struct Running {
    task: tokio::task::JoinHandle<()>,
    endpoint: String,
    device_id: String,
    /// Latest model-sync progress, polled by `status()`.
    sync: Arc<Mutex<Option<SyncProgress>>>,
    /// Latest repository listing pushed by the router.
    repo: RepoModelsState,
    /// Queue of frames from the UI (repository listing, `ModelWanted`).
    commands: mpsc::Sender<WorkerMessage>,
    /// Whether the gRPC session is currently established.
    link: LinkStatus,
}

static HANDLES: LazyLock<Mutex<HashMap<i64, Running>>> =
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

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for AppLogLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let metadata = event.metadata();
        let level = match *metadata.level() {
            tracing::Level::ERROR => "ERROR",
            tracing::Level::WARN => "WARN",
            tracing::Level::INFO => "INFO",
            _ => return,
        };
        let mut message = String::new();
        event.record(&mut MessageVisitor(&mut message));
        // The page shows one line per entry.
        let message = message.replace('\n', " ");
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
struct StartConfig {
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
    platform: String,
    #[serde(default)]
    os_version: String,
    #[serde(default)]
    device_model: String,
    #[serde(default)]
    manufacturer: String,
    #[serde(default)]
    app_version: String,
    #[serde(default)]
    cpu_abi: String,
    /// Free RAM/disk at start-up, bytes.
    #[serde(default)]
    ram_free_bytes: u64,
    #[serde(default)]
    disk_free_bytes: u64,
    /// Largest context the device can hold.
    #[serde(default)]
    max_context: u32,
    /// llama.cpp build string, when the app knows it.
    #[serde(default)]
    llama_cpp_build: String,
    /// Compute backend: `cpu`, `vulkan`, `metal`, `qnn` or `coreml`.
    #[serde(default)]
    backend: String,
    /// The app's chosen default model, reported to the router in `Hello`.
    #[serde(default)]
    default_model: String,
    /// Use the deterministic mock engine (UI development without a model).
    #[serde(default)]
    mock: bool,
}

fn parse_backend(value: &str) -> Backend {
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
    /// Latest repository listing; absent until the UI asks for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<RepoStatus>,
}

/// JSON-friendly projection of [`RepoModels`] (prost types have no serde).
#[derive(Debug, Serialize)]
struct RepoStatus {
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
}

impl RepoStatus {
    fn from_models(repo: &RepoModels) -> Self {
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
}

impl SyncStatus {
    fn from_progress(progress: &SyncProgress) -> Self {
        Self {
            model_id: progress.model_id.clone(),
            received_bytes: progress.received_bytes,
            total_bytes: progress.total_bytes,
            phase: phase_name(progress.phase),
            error: progress.error.clone(),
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

fn start(json: &str) -> Result<i64, String> {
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
        if model.is_empty() { "Android".to_owned() } else { model.to_owned() }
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
    session_config.sync_progress = {
        let state = sync_state.clone();
        ProgressSink::new(move |progress| {
            *state.lock().expect("sync state poisoned") = Some(progress.clone());
        })
    };
    let session = Session::new(session_config, engine);
    let link = session.link_status();
    let repo = session.repo_models_state();
    let commands = session.command_sender();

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
            repo,
            commands,
            link,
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
pub extern "system" fn Java_dev_bicycle_app_NativeWorker_stop(    _env: JNIEnv,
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

/// `wantModel(handle: Long, modelId: String)` - ask the router to sync a model.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_bicycle_app_NativeWorker_wantModel(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    model_id: JString,
) {
    let model_id: String = match env.get_string(&model_id) {
        Ok(value) => value.into(),
        Err(_) => return,
    };
    if model_id.trim().is_empty() {
        return;
    }
    let handles = HANDLES.lock().expect("handles poisoned");
    if let Some(running) = handles.get(&handle) {
        let _ = running.commands.try_send(WorkerMessage::session(
            worker_message::Body::ModelWanted(ModelWanted { model_id }),
        ));
    }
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
    fn status_of_unknown_handle_is_stopped() {
        let handles = HANDLES.lock().unwrap();
        assert!(handles.get(&9999).is_none());
    }
}
