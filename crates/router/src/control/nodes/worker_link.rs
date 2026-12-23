//! Worker link: the gRPC endpoint phone workers dial into, plus the live
//! connection table the rest of the router uses to reach them.
//!
//! One long-lived bidirectional stream (`Connect`) carries every logical
//! request; frames are correlated by `request_id` (see
//! `docs/worker-protocol.md` §4–§5).

use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use bicycle_protocol::{
    session::new_request_id,
    state::Backend as WorkerBackend,
    time::now_unix,
    v1::{
        self, DeviceStatus, Hello, HelloAck, RouterMessage, StopRequest, WorkerMessage, gen_event,
        router_message, router_server::Router, worker_message,
    },
    version::PROTOCOL_VERSION,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, mpsc};
use tokio_stream::{StreamExt as _, wrappers::ReceiverStream};
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status, Streaming};

use super::model_pull::{ModelPull, handle_model_wanted, send_repo_models};
use crate::{
    config::PairingApproval,
    control::access::pairing::{
        PairingError, PairingManager, PairingRequest, TOKEN_BYTES, constant_time_eq, random_hex,
    },
    control::nodes::registry::{DeviceEntry, DeviceRegistry},
    control::nodes::scheduler::{Scheduler, WorkerInfo, WorkerLease},
};

/// Heartbeat interval handed to workers during the handshake (seconds).
pub const HEARTBEAT_SECS: u32 = 10;
/// A connection that sends nothing for this long is considered dead.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// The handshake must finish within this window.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// Buffered frames per direction and worker.
pub const FRAME_CAPACITY: usize = 64;
/// Failed handshakes before a device is put in cooldown.
pub const MAX_AUTH_FAILURES: u32 = 5;
/// Cooldown after repeated handshake failures.
pub const AUTH_COOLDOWN: Duration = Duration::from_secs(60);
/// How long a phone-initiated pull waits for the PC-side download to finish.
/// How long a client nonce is remembered for replay detection.
pub const NONCE_TTL: Duration = Duration::from_secs(600);
/// Nonces remembered per device.
pub const NONCE_CAPACITY: usize = 32;
/// Longest accepted device id: it keys in-memory tables.
pub const MAX_DEVICE_ID_LEN: usize = 128;
/// Longest accepted client nonce (real nonces are 16 bytes).
pub const MAX_CLIENT_NONCE_LEN: usize = 64;
/// Devices tracked by the replay cache and the auth-failure table.
pub const MAX_TRACKED_DEVICES: usize = 256;

// ============================================================================
// Connection table
// ============================================================================

/// What a pending request expects back from the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestKind {
    Generate,
    Sync,
    Load,
    Switch,
    Status,
    Delete,
    Embed,
}

/// One request awaiting worker frames.
#[derive(Debug)]
pub struct PendingRequest {
    tx: mpsc::Sender<WorkerMessage>,
    /// Read when cancel/switch semantics land.
    #[allow(dead_code)]
    kind: RequestKind,
}

/// Live state of one connected worker.
#[derive(Debug)]
pub struct WorkerHandle {
    pub tx: mpsc::Sender<RouterMessage>,
    pub status: DeviceStatus,
    /// Whether the engine reported an embedding backend in `Hello.caps`.
    pub supports_embeddings: bool,
    /// Default sampling parameters reported by the device in `Hello.caps`.
    pub default_sampling: Option<v1::SamplingParams>,
    pub last_seen: Instant,
    pub pending: HashMap<String, PendingRequest>,
    /// Monotonic id of this connection. A reconnect replaces the entry, and
    /// the replaced connection must not unregister its successor when its
    /// read loop finally ends.
    pub connection_id: u64,
    /// Cancelled when a newer connection for the same device replaces this
    /// one, so the old read loop stops mutating shared state.
    pub cancel: CancellationToken,
}

/// Router-side per-device sampling defaults configured on the console device
/// card. Unset fields fall back to the phone-reported `Hello` defaults (and
/// then router defaults); persisted to `<data_dir>/device-sampling.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SamplingPatch {
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub top_p: Option<f32>,
    #[serde(default)]
    pub top_k: Option<u32>,
    #[serde(default)]
    pub repeat_penalty: Option<f32>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub seed: Option<u64>,
}

impl SamplingPatch {
    pub fn is_empty(&self) -> bool {
        self.temperature.is_none()
            && self.top_p.is_none()
            && self.top_k.is_none()
            && self.repeat_penalty.is_none()
            && self.max_tokens.is_none()
            && self.seed.is_none()
    }

    pub fn validate(&self) -> Result<(), String> {
        if let Some(v) = self.temperature
            && (!v.is_finite() || !(0.0..=2.0).contains(&v))
        {
            return Err("temperature 必须在 0–2 之间".to_owned());
        }
        if let Some(v) = self.top_p
            && (!v.is_finite() || v <= 0.0 || v > 1.0)
        {
            return Err("top_p 必须在 (0, 1] 之间".to_owned());
        }
        if let Some(v) = self.top_k
            && v == 0
        {
            return Err("top_k 必须大于 0".to_owned());
        }
        if let Some(v) = self.repeat_penalty
            && (!v.is_finite() || v <= 0.0)
        {
            return Err("repeat_penalty 必须大于 0".to_owned());
        }
        if let Some(v) = self.max_tokens
            && v == 0
        {
            return Err("max_tokens 必须大于 0".to_owned());
        }
        Ok(())
    }

    fn apply_to(&self, base: &mut v1::SamplingParams) {
        if let Some(v) = self.temperature {
            base.temperature = v;
        }
        if let Some(v) = self.top_p {
            base.top_p = v;
        }
        if let Some(v) = self.top_k {
            base.top_k = v;
        }
        if let Some(v) = self.repeat_penalty {
            base.repeat_penalty = v;
        }
        if let Some(v) = self.max_tokens {
            base.max_tokens = v;
        }
        if let Some(v) = self.seed {
            base.seed = v;
        }
    }
}

fn merge_sampling(
    reported: Option<v1::SamplingParams>,
    patch: &SamplingPatch,
) -> Option<v1::SamplingParams> {
    if reported.is_none() && patch.is_empty() {
        return None;
    }
    let mut base = reported.unwrap_or(v1::SamplingParams {
        temperature: 0.7,
        top_p: 0.95,
        top_k: 40,
        repeat_penalty: 1.1,
        max_tokens: 4096,
        seed: 0,
    });
    patch.apply_to(&mut base);
    Some(base)
}

/// Handle to every currently connected worker, shared by the gRPC service and
/// the HTTP layer.
#[derive(Debug, Clone, Default)]
pub struct ConnectionManager {
    inner: Arc<Mutex<HashMap<String, WorkerHandle>>>,
    next_connection_id: Arc<AtomicU64>,
    sampling_patches: Arc<StdMutex<HashMap<String, SamplingPatch>>>,
    sampling_file: Arc<StdMutex<Option<PathBuf>>>,
}

impl ConnectionManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert (or replace) a worker connection; returns its connection id.
    ///
    /// A replaced connection is cancelled first: its read loop must not keep
    /// delivering frames or updating status under the same device id.
    pub async fn register(&self, device_id: String, mut handle: WorkerHandle) -> u64 {
        let connection_id = self.next_connection_id.fetch_add(1, Ordering::Relaxed);
        handle.connection_id = connection_id;
        let mut inner = self.inner.lock().await;
        if let Some(previous) = inner.insert(device_id, handle) {
            previous.cancel.cancel();
        }
        connection_id
    }

    /// Remove a worker; pending requests fail because their senders drop.
    pub async fn unregister(&self, device_id: &str) -> bool {
        self.inner.lock().await.remove(device_id).is_some()
    }

    /// Remove a worker only when `connection_id` is still the live
    /// connection. A connection that was replaced by a reconnect returns
    /// `false` and leaves the successor in place.
    pub async fn unregister_current(&self, device_id: &str, connection_id: u64) -> bool {
        let mut inner = self.inner.lock().await;
        let is_current = inner
            .get(device_id)
            .is_some_and(|worker| worker.connection_id == connection_id);
        if is_current {
            inner.remove(device_id);
        }
        is_current
    }

    pub async fn is_online(&self, device_id: &str) -> bool {
        self.inner.lock().await.contains_key(device_id)
    }

    pub async fn online_count(&self) -> usize {
        self.inner.lock().await.len()
    }

    pub async fn status(&self, device_id: &str) -> Option<DeviceStatus> {
        self.inner
            .lock()
            .await
            .get(device_id)
            .map(|w| w.status.clone())
    }

    /// Whether the worker's engine reported embedding support at Hello time.
    /// Workers that never connected report `false`.
    pub async fn supports_embeddings(&self, device_id: &str) -> bool {
        self.inner
            .lock()
            .await
            .get(device_id)
            .is_some_and(|w| w.supports_embeddings)
    }

    /// Default sampling parameters for a device: phone-reported `Hello`
    /// defaults overlaid with the router's console-configured device patch.
    pub async fn default_sampling(&self, device_id: &str) -> Option<v1::SamplingParams> {
        let reported = self
            .inner
            .lock()
            .await
            .get(device_id)
            .and_then(|w| w.default_sampling);
        let patch = self
            .sampling_patches
            .lock()
            .ok()
            .and_then(|map| map.get(device_id).cloned())
            .unwrap_or_default();
        merge_sampling(reported, &patch)
    }

    /// Default sampling parameters of all connected workers that reported them.
    pub async fn default_samplings(&self) -> HashMap<String, v1::SamplingParams> {
        let patches = self.sampling_patches();
        self.inner
            .lock()
            .await
            .iter()
            .filter_map(|(id, w)| {
                let patch = patches.get(id).cloned().unwrap_or_default();
                merge_sampling(w.default_sampling, &patch).map(|merged| (id.clone(), merged))
            })
            .collect()
    }

    /// Load persisted device sampling patches from `path` at startup.
    pub fn load_sampling_patches(&self, path: PathBuf) {
        let map: HashMap<String, SamplingPatch> = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|err| {
                tracing::warn!(%err, path = %path.display(), "ignoring corrupt device-sampling.json");
                HashMap::new()
            }),
            Err(_) => HashMap::new(),
        };
        if let Ok(mut guard) = self.sampling_patches.lock() {
            *guard = map;
        }
        if let Ok(mut slot) = self.sampling_file.lock() {
            *slot = Some(path);
        }
    }

    /// Raw router-configured patch for a device (only fields set in the UI).
    pub fn sampling_patch(&self, device_id: &str) -> SamplingPatch {
        self.sampling_patches
            .lock()
            .ok()
            .and_then(|map| map.get(device_id).cloned())
            .unwrap_or_default()
    }

    pub fn sampling_patches(&self) -> HashMap<String, SamplingPatch> {
        self.sampling_patches
            .lock()
            .map(|map| map.clone())
            .unwrap_or_default()
    }

    /// Save a device's router-configured sampling patch (all-None clears it)
    /// and atomically persist it to disk when a store path is configured.
    pub async fn set_sampling_patch(
        &self,
        device_id: &str,
        patch: SamplingPatch,
    ) -> Result<(), String> {
        patch.validate()?;
        let next_map = {
            let mut map = self
                .sampling_patches
                .lock()
                .map_err(|_| "sampling map lock poisoned".to_owned())?;
            if patch.is_empty() {
                map.remove(device_id);
            } else {
                map.insert(device_id.to_owned(), patch);
            }
            map.clone()
        };
        let path = self.sampling_file.lock().ok().and_then(|slot| slot.clone());
        if let Some(path) = path {
            let text = serde_json::to_string_pretty(&next_map)
                .map_err(|err| format!("serialize device sampling: {err}"))?;
            let tmp = path.with_extension("json.tmp");
            tokio::fs::write(&tmp, text)
                .await
                .map_err(|err| format!("save device sampling failed: {err}"))?;
            tokio::fs::rename(&tmp, &path)
                .await
                .map_err(|err| format!("save device sampling failed: {err}"))?;
        }
        Ok(())
    }

    /// Status snapshot of every connected worker.
    pub async fn list(&self) -> Vec<DeviceStatus> {
        self.inner
            .lock()
            .await
            .values()
            .map(|w| w.status.clone())
            .collect()
    }

    async fn update_status(&self, device_id: &str, status: DeviceStatus) {
        if let Some(worker) = self.inner.lock().await.get_mut(device_id) {
            worker.status = status;
            worker.last_seen = Instant::now();
        }
    }

    /// Record the model a worker now has loaded (after a successful load or
    /// switch), so the overview and the scheduler stay in sync.
    pub async fn set_active_model(&self, device_id: &str, model: Option<&str>) {
        if let Some(worker) = self.inner.lock().await.get_mut(device_id) {
            worker.status.active_model = model.unwrap_or_default().to_owned();
            worker.status.runtime_state = if model.is_some() {
                v1::RuntimeState::Ready as i32
            } else {
                worker.status.engine_params = None;
                worker.status.n_ctx = 0;
                v1::RuntimeState::Unloaded as i32
            };
            worker.last_seen = Instant::now();
        }
    }

    async fn touch(&self, device_id: &str) {
        if let Some(worker) = self.inner.lock().await.get_mut(device_id) {
            worker.last_seen = Instant::now();
        }
    }

    /// Send one logical request and return the stream of worker frames for it.
    ///
    /// Dropping the returned [`Generation`] sends a `StopRequest` for the
    /// request (idempotent when it already finished).
    pub async fn dispatch(
        &self,
        device_id: &str,
        kind: RequestKind,
        body: router_message::Body,
    ) -> Result<Generation, LinkError> {
        let request_id = new_request_id();
        let (tx, rx) = mpsc::channel(FRAME_CAPACITY);

        let worker_tx = {
            let mut inner = self.inner.lock().await;
            let worker = inner
                .get_mut(device_id)
                .ok_or_else(|| LinkError::Offline(device_id.to_owned()))?;
            worker
                .pending
                .insert(request_id.clone(), PendingRequest { tx, kind });
            let frame = RouterMessage::request(request_id.clone(), body);
            if worker.tx.try_send(frame).is_err() {
                worker.pending.remove(&request_id);
                return Err(LinkError::Busy(device_id.to_owned()));
            }
            worker.tx.clone()
        };

        Ok(Generation {
            request_id,
            rx,
            worker_tx,
            buffered: VecDeque::new(),
            lease: None,
        })
    }

    /// Send a session-level frame (no request id) to one worker.
    ///
    /// Returns `false` when the worker is gone or its outbound queue is full.
    pub async fn send_session(&self, device_id: &str, body: router_message::Body) -> bool {
        let mut inner = self.inner.lock().await;
        let Some(worker) = inner.get_mut(device_id) else {
            return false;
        };
        worker.tx.try_send(RouterMessage::session(body)).is_ok()
    }

    /// Route a worker frame to the request waiting for it.
    ///
    /// This runs on the single read loop, so it must never wait: a consumer
    /// that cannot keep up with its bounded channel is cancelled (the
    /// documented flow-control policy) instead of stalling every other
    /// request, heartbeat and status frame on the connection.
    async fn deliver(&self, device_id: &str, message: WorkerMessage) {
        let tx = {
            let mut inner = self.inner.lock().await;
            let Some(worker) = inner.get_mut(device_id) else {
                return;
            };
            worker.last_seen = Instant::now();
            if is_terminal(&message) {
                worker.pending.remove(&message.request_id).map(|p| p.tx)
            } else {
                worker
                    .pending
                    .get(&message.request_id)
                    .map(|p| p.tx.clone())
            }
        };
        let Some(tx) = tx else { return };
        match tx.try_send(message) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(message)) => {
                let mut inner = self.inner.lock().await;
                if let Some(worker) = inner.get_mut(device_id)
                    && worker.pending.remove(&message.request_id).is_some()
                {
                    tracing::warn!(
                        %device_id,
                        request_id = %message.request_id,
                        "request consumer too slow; cancelling it"
                    );
                    let _ = worker.tx.try_send(RouterMessage::request(
                        message.request_id.clone(),
                        router_message::Body::Stop(StopRequest {
                            target_request_id: message.request_id,
                        }),
                    ));
                }
            }
            Err(mpsc::error::TrySendError::Closed(message)) => {
                // The caller went away: forget the request so it cannot leak.
                if let Some(worker) = self.inner.lock().await.get_mut(device_id) {
                    worker.pending.remove(&message.request_id);
                }
            }
        }
    }
}

/// One in-flight logical request, fed by the worker connection.
#[derive(Debug)]
pub struct Generation {
    pub request_id: String,
    rx: mpsc::Receiver<WorkerMessage>,
    worker_tx: mpsc::Sender<RouterMessage>,
    /// Frames read while inspecting the stream, returned to the caller.
    buffered: VecDeque<WorkerMessage>,
    /// Worker capacity held until this request ends.
    lease: Option<WorkerLease>,
}

impl Generation {
    /// Next frame from the worker; `None` once the request is finished or the
    /// connection is gone.
    pub async fn next(&mut self) -> Option<WorkerMessage> {
        if let Some(frame) = self.buffered.pop_front() {
            return Some(frame);
        }
        self.rx.recv().await
    }

    /// Non-blocking variant for callers that also poll other state.
    pub fn try_next(&mut self) -> Option<WorkerMessage> {
        self.buffered
            .pop_front()
            .or_else(|| self.rx.try_recv().ok())
    }

    /// Put an already-read frame back at the front of the stream.
    pub fn put_back(&mut self, frame: WorkerMessage) {
        self.buffered.push_front(frame);
    }

    /// Keep a worker slot reserved until this generation is dropped.
    pub fn hold(&mut self, lease: WorkerLease) {
        self.lease = Some(lease);
    }
}

#[cfg(test)]
impl Generation {
    /// A generation preloaded with `frames`, for tests without a worker.
    pub(crate) fn test(frames: Vec<WorkerMessage>) -> Self {
        let (_tx, rx) = mpsc::channel(8);
        let (worker_tx, _worker_rx) = mpsc::channel(8);
        Self {
            request_id: "test".into(),
            rx,
            worker_tx,
            buffered: frames.into(),
            lease: None,
        }
    }
}

impl Drop for Generation {
    fn drop(&mut self) {
        let stop = RouterMessage::request(
            self.request_id.clone(),
            router_message::Body::Stop(StopRequest {
                target_request_id: self.request_id.clone(),
            }),
        );
        match self.worker_tx.try_send(stop) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(stop)) => {
                // Cancellation must not be lost when the outbound queue is
                // full: wait for a slot in a task instead of dropping it.
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let tx = self.worker_tx.clone();
                    handle.spawn(async move {
                        let _ = tx.send(stop).await;
                    });
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {}
        }
        // Release the worker slot last.
        self.lease.take();
    }
}

/// Whether a worker frame ends its logical request.
fn is_terminal(message: &WorkerMessage) -> bool {
    use v1::{RuntimeState, SwitchPhase, SyncPhase, worker_message::Body};
    match &message.body {
        Some(Body::GenEvent(event)) => matches!(
            event.event,
            Some(gen_event::Event::Finished(_)) | Some(gen_event::Event::Error(_))
        ),
        Some(Body::Error(_)) => true,
        Some(Body::SyncProgress(progress)) => matches!(
            SyncPhase::try_from(progress.phase),
            Ok(SyncPhase::Done | SyncPhase::Failed)
        ),
        Some(Body::ModelState(state)) => matches!(
            RuntimeState::try_from(state.state),
            Ok(RuntimeState::Ready | RuntimeState::Unloaded | RuntimeState::Failed)
        ),
        Some(Body::SwitchEvent(event)) => matches!(
            SwitchPhase::try_from(event.phase),
            Ok(SwitchPhase::Ready | SwitchPhase::Failed)
        ),
        _ => false,
    }
}

/// Errors from the connection table.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LinkError {
    #[error("worker {0:?} is not connected")]
    Offline(String),
    #[error("worker {0:?} cannot accept more requests right now")]
    Busy(String),
}

// ============================================================================
// Phone-initiated model pulls
// ============================================================================
// gRPC service
// ============================================================================

/// `Router` gRPC service: authenticates workers and registers their session.
#[derive(Clone)]
pub struct WorkerLink {
    pub connections: ConnectionManager,
    pub pairing: Arc<PairingManager>,
    pub registry: Arc<StdMutex<DeviceRegistry>>,
    pub scheduler: Arc<Mutex<Scheduler>>,
    /// Repository access for phone-initiated pulls; `None` disables them.
    pull: Option<ModelPull>,
    /// What to do with a first-time discovery pairing.
    approval: PairingApproval,
    /// How long a phone waits for that decision.
    approval_timeout: Duration,
    replay: Arc<StdMutex<ReplayCache>>,
    failures: Arc<StdMutex<HashMap<String, FailureState>>>,
}

/// Outcome of a successful `Hello`.
enum Auth {
    /// First contact: the router minted this device token.
    Issued(String),
    /// Existing paired device.
    Known,
}

/// Device identity a worker reports in `Hello.caps`.
#[derive(Debug, Default, Clone)]
pub struct ReportedDevice {
    platform: Option<String>,
    model: Option<String>,
    os_version: Option<String>,
    app_version: Option<String>,
    default_model: Option<String>,
}

impl ReportedDevice {
    pub fn from_hello(hello: &Hello) -> Self {
        let caps = hello.caps.as_ref();
        let field = |value: Option<&String>| value.filter(|v| !v.is_empty()).cloned();
        Self {
            platform: field(caps.map(|c| &c.platform)),
            model: field(caps.map(|c| &c.device_model)),
            os_version: field(caps.map(|c| &c.os_version)),
            app_version: field(caps.map(|c| &c.app_version)),
            default_model: field(caps.map(|c| &c.default_model)),
        }
    }

    /// Fill an entry, keeping older values when the peer did not report them.
    pub fn apply_to(&self, entry: &mut DeviceEntry) {
        if let Some(platform) = &self.platform {
            entry.platform = Some(platform.clone());
        }
        if let Some(model) = &self.model {
            entry.model = Some(model.clone());
        }
        if let Some(os_version) = &self.os_version {
            entry.os_version = Some(os_version.clone());
        }
        if let Some(app_version) = &self.app_version {
            entry.app_version = Some(app_version.clone());
        }
        if let Some(default_model) = &self.default_model {
            entry.default_model = Some(default_model.clone());
        }
    }
}

/// Refresh a known device from a `Hello`: registration info always updates,
/// but a name set from the PC console is kept.
fn merge_hello(entry: &mut DeviceEntry, hello: &Hello, peer: Option<SocketAddr>) {
    if !hello.client_name.is_empty() && !entry.name_locked {
        entry.name = hello.client_name.clone();
    }
    ReportedDevice::from_hello(hello).apply_to(entry);
    if let Some(addr) = peer {
        entry.last_addr = Some(addr.to_string());
    }
    entry.last_seen = Some(now_unix().to_string());
}

impl WorkerLink {
    pub fn new(
        pairing: Arc<PairingManager>,
        registry: Arc<StdMutex<DeviceRegistry>>,
        scheduler: Arc<Mutex<Scheduler>>,
    ) -> Self {
        Self {
            connections: ConnectionManager::new(),
            pairing,
            registry,
            scheduler,
            pull: None,
            // Direct pairing by default; the server sets the configured policy.
            approval: PairingApproval::Allow,
            approval_timeout: Duration::from_secs(120),
            replay: Arc::new(StdMutex::new(ReplayCache::default())),
            failures: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    /// Set how first-time pairing from LAN discovery is handled.
    pub fn with_pairing_approval(mut self, approval: PairingApproval, timeout: Duration) -> Self {
        self.approval = approval;
        self.approval_timeout = timeout;
        self
    }

    /// Enable phone-initiated repository browsing and model pulls.
    pub fn with_model_pull(mut self, pull: ModelPull) -> Self {
        self.pull = Some(pull);
        self
    }

    /// Wrap into the generated tonic server.
    pub fn into_server(self) -> v1::router_server::RouterServer<Self> {
        v1::router_server::RouterServer::new(self)
    }

    /// Check version, nonce and credentials. First contact exchanges the
    /// pairing secret for a per-device token.
    async fn authenticate(&self, hello: &Hello, peer: Option<SocketAddr>) -> Result<Auth, Status> {
        if hello.device_id.is_empty() {
            return Err(Status::invalid_argument("hello: missing device_id"));
        }
        if hello.device_id.len() > MAX_DEVICE_ID_LEN {
            return Err(Status::invalid_argument("hello: device_id too long"));
        }
        if hello.client_nonce.is_empty() {
            return Err(Status::invalid_argument("hello: missing client_nonce"));
        }
        if hello.client_nonce.len() > MAX_CLIENT_NONCE_LEN {
            return Err(Status::invalid_argument("hello: client_nonce too long"));
        }
        if hello.protocol_version != PROTOCOL_VERSION {
            return Err(Status::failed_precondition(format!(
                "protocol version mismatch: worker={}, router={PROTOCOL_VERSION}",
                hello.protocol_version
            )));
        }

        if !self.replay.lock().expect("replay poisoned").check(
            &hello.device_id,
            &hello.client_nonce,
            Instant::now(),
        ) {
            return Err(Status::unauthenticated("replayed client nonce"));
        }
        if self
            .failures
            .lock()
            .expect("failures poisoned")
            .get(&failure_key(&hello.device_id, peer))
            .and_then(|state| state.cooldown_until)
            .is_some_and(|until| Instant::now() < until)
        {
            return Err(Status::resource_exhausted(
                "too many failed attempts; retry later",
            ));
        }

        let reported = ReportedDevice::from_hello(hello);
        let outcome = if !hello.device_token.is_empty() {
            // Clone the matching entry before deciding, so the registry lock
            // is not held while the entry is refreshed below.
            let known = {
                let registry = self.registry.lock().expect("registry poisoned");
                registry
                    .get(&hello.device_id)
                    .filter(|entry| constant_time_eq(&hello.device_token, &entry.token))
                    .cloned()
            };
            match known {
                Some(mut entry) => {
                    // Registration info may have changed (app update, OS
                    // upgrade, renamed device): refresh it on every Hello.
                    merge_hello(&mut entry, hello, peer);
                    let mut registry = self.registry.lock().expect("registry poisoned");
                    registry.upsert(entry);
                    if let Err(err) = registry.save() {
                        tracing::warn!(%err, "failed to refresh the device registry");
                    }
                    Ok(Auth::Known)
                }
                None => Err(Status::unauthenticated("invalid device token")),
            }
        } else if !hello.pairing_secret.is_empty() {
            // Verify first (no consume): when the console must approve, the
            // QR stays valid until the user decides.
            match self.pairing.verify_pairing_secret(&hello.pairing_secret) {
                Ok(()) => {
                    let confirmed = if hello.discovered {
                        self.confirm_pairing(hello, &reported, peer).await
                    } else {
                        Ok(())
                    };
                    match confirmed {
                        Ok(()) => match self
                            .pairing
                            .verify_and_consume_pairing_secret(&hello.pairing_secret)
                        {
                            // Consume atomically: a concurrent Hello carrying
                            // the same QR secret cannot also get a token.
                            Ok(()) => self.issue_device_token(hello, &reported, peer),
                            Err(err) => Err(map_pairing_error(err)),
                        },
                        Err(status) => Err(status),
                    }
                }
                Err(PairingError::PairingExpired) => {
                    Err(Status::unauthenticated("pairing secret expired"))
                }
                Err(err) => Err(map_pairing_error(err)),
            }
        } else if hello.pair_request {
            // No secret: the console's confirmation is the trust anchor.
            match self.confirm_pairing(hello, &reported, peer).await {
                Ok(()) => self.issue_device_token(hello, &reported, peer),
                Err(status) => Err(status),
            }
        } else {
            Err(Status::unauthenticated("invalid pairing secret"))
        };

        match &outcome {
            Ok(_) => {
                self.failures
                    .lock()
                    .expect("failures poisoned")
                    .remove(&failure_key(&hello.device_id, peer));
            }
            Err(_) => {
                let mut failures = self.failures.lock().expect("failures poisoned");
                let key = failure_key(&hello.device_id, peer);
                // Bound the table: device ids are attacker-chosen before auth.
                if !failures.contains_key(&key) && failures.len() >= MAX_TRACKED_DEVICES {
                    let oldest = failures
                        .iter()
                        .min_by_key(|(_, state)| state.last_failure)
                        .map(|(key, _)| key.clone());
                    if let Some(oldest) = oldest {
                        failures.remove(&oldest);
                    }
                }
                let state = failures.entry(key).or_default();
                state.count += 1;
                state.last_failure = Some(Instant::now());
                if state.count >= MAX_AUTH_FAILURES {
                    state.count = 0;
                    state.cooldown_until = Some(Instant::now() + AUTH_COOLDOWN);
                }
            }
        }
        outcome
    }
}

/// Auth-failure key: the device claim plus the peer address, so an attacker
/// cannot lock a real phone out by sending bad Hellos with its device id.
fn failure_key(device_id: &str, peer: Option<SocketAddr>) -> String {
    match peer {
        Some(addr) => format!("{device_id}@{}", addr.ip()),
        None => device_id.to_owned(),
    }
}

impl WorkerLink {
    /// Apply the configured policy to a first-time discovery pairing.
    ///
    /// `Ask` shows the request in the desktop console and waits for its
    /// decision; `Allow`/`Deny` answer immediately.
    async fn confirm_pairing(
        &self,
        hello: &Hello,
        reported: &ReportedDevice,
        peer: Option<SocketAddr>,
    ) -> Result<(), Status> {
        match self.approval {
            PairingApproval::Allow => Ok(()),
            PairingApproval::Deny => Err(Status::permission_denied(
                "discovery pairing is disabled on this router",
            )),
            PairingApproval::Ask => {
                let approvals = self.pairing.approvals();
                let view = PairingRequest {
                    id: bicycle_protocol::session::new_request_id(),
                    device_id: hello.device_id.clone(),
                    name: hello.client_name.clone(),
                    platform: reported.platform.clone().unwrap_or_default(),
                    model: reported.model.clone().unwrap_or_default(),
                    app_version: reported.app_version.clone().unwrap_or_default(),
                    peer: peer.map(|addr| addr.to_string()).unwrap_or_default(),
                    requested_at_unix: now_unix(),
                };
                let request_id = view.id.clone();
                let decision = approvals.request(view);
                tracing::info!(
                    %request_id,
                    device_id = %hello.device_id,
                    "pairing approval requested"
                );
                match tokio::time::timeout(self.approval_timeout, decision).await {
                    Ok(Ok(true)) => Ok(()),
                    Ok(Ok(false)) => Err(Status::permission_denied("pairing rejected on the PC")),
                    Ok(Err(_)) => Err(Status::aborted("pairing request withdrawn")),
                    Err(_) => {
                        approvals.withdraw(&request_id);
                        Err(Status::deadline_exceeded("pairing approval timed out"))
                    }
                }
            }
        }
    }

    /// Mint the device token, register the device and report it.
    fn issue_device_token(
        &self,
        hello: &Hello,
        reported: &ReportedDevice,
        peer: Option<SocketAddr>,
    ) -> Result<Auth, Status> {
        let token = random_hex(TOKEN_BYTES);
        let mut entry = DeviceEntry {
            id: hello.device_id.clone(),
            name: hello.client_name.clone(),
            fingerprint: String::new(),
            token: token.clone(),
            platform: None,
            model: None,
            os_version: None,
            app_version: None,
            default_model: None,
            last_addr: peer.map(|addr| addr.to_string()),
            last_seen: Some(now_unix().to_string()),
            name_locked: false,
        };
        reported.apply_to(&mut entry);
        if entry.name.is_empty() {
            entry.name = entry
                .model
                .clone()
                .unwrap_or_else(|| hello.device_id.clone());
        }
        let saved = {
            let mut registry = self.registry.lock().expect("registry poisoned");
            registry.upsert(entry);
            registry.save()
        };
        if let Err(err) = saved {
            return Err(Status::internal(format!("save device registry: {err}")));
        }
        Ok(Auth::Issued(token))
    }
}

fn map_pairing_error(err: PairingError) -> Status {
    match err {
        PairingError::VersionMismatch { .. } => Status::failed_precondition(err.to_string()),
        PairingError::Unauthorized => Status::unauthenticated("invalid credential"),
        PairingError::PairingExpired => Status::unauthenticated("pairing secret expired"),
        PairingError::FingerprintMismatch => Status::permission_denied(err.to_string()),
        internal @ (PairingError::Io(_) | PairingError::Json(_)) => {
            tracing::error!(%internal, "pairing state store failed");
            Status::internal("pairing service unavailable")
        }
    }
}

/// Recent client nonces per device, to reject replays.
#[derive(Debug)]
pub struct ReplayCache {
    ttl: Duration,
    capacity: usize,
    pub seen: HashMap<String, VecDeque<(Vec<u8>, Instant)>>,
}

impl Default for ReplayCache {
    fn default() -> Self {
        Self::new(NONCE_TTL, NONCE_CAPACITY)
    }
}

impl ReplayCache {
    pub fn new(ttl: Duration, capacity: usize) -> Self {
        Self {
            ttl,
            capacity,
            seen: HashMap::new(),
        }
    }

    /// Record `nonce`; returns `false` when it was already seen (a replay).
    pub fn check(&mut self, device_id: &str, nonce: &[u8], now: Instant) -> bool {
        // Bound the table: device ids are attacker-chosen before auth, so
        // new ids must evict the least recently active device.
        if !self.seen.contains_key(device_id) && self.seen.len() >= MAX_TRACKED_DEVICES {
            let oldest = self
                .seen
                .iter()
                .min_by_key(|(_, queue)| queue.front().map(|(_, at)| *at))
                .map(|(id, _)| id.clone());
            if let Some(oldest) = oldest {
                self.seen.remove(&oldest);
            }
        }
        let queue = self.seen.entry(device_id.to_owned()).or_default();
        while let Some((_, at)) = queue.front() {
            if now.duration_since(*at) > self.ttl {
                queue.pop_front();
            } else {
                break;
            }
        }
        if queue.iter().any(|(seen, _)| seen == nonce) {
            return false;
        }
        queue.push_back((nonce.to_vec(), now));
        while queue.len() > self.capacity {
            queue.pop_front();
        }
        true
    }
}

#[derive(Debug, Default)]
struct FailureState {
    count: u32,
    cooldown_until: Option<Instant>,
    last_failure: Option<Instant>,
}

#[tonic::async_trait]
impl Router for WorkerLink {
    type ConnectStream =
        std::pin::Pin<Box<dyn tokio_stream::Stream<Item = Result<RouterMessage, Status>> + Send>>;

    async fn connect(
        &self,
        request: Request<Streaming<WorkerMessage>>,
    ) -> Result<Response<Self::ConnectStream>, Status> {
        // Peer address for the registry's `last_addr` (shown in the PC UI
        // while a device is offline).
        let peer = request.remote_addr();
        let mut inbound = request.into_inner();

        let first = tokio::time::timeout(HELLO_TIMEOUT, inbound.message())
            .await
            .map_err(|_| Status::deadline_exceeded("hello timeout"))?
            .map_err(|err| Status::internal(err.to_string()))?
            .ok_or_else(|| Status::invalid_argument("expected hello"))?;

        let Some(worker_message::Body::Hello(hello)) = first.body else {
            return Err(Status::invalid_argument("first frame must be hello"));
        };
        let auth = self.authenticate(&hello, peer).await?;
        let (router_id, router_name) = {
            let identity = self.pairing.identity();
            (identity.router_id.clone(), identity.router_name.clone())
        };

        let (tx, rx) = mpsc::channel(FRAME_CAPACITY);
        let ack = HelloAck {
            router_id,
            router_name,
            protocol_version: PROTOCOL_VERSION,
            server_nonce: random_nonce(),
            heartbeat_secs: HEARTBEAT_SECS,
            issued_device_token: match auth {
                Auth::Issued(token) => token,
                Auth::Known => String::new(),
            },
        };
        tx.send(RouterMessage::request(
            "",
            router_message::Body::HelloAck(ack),
        ))
        .await
        .map_err(|_| Status::internal("worker went away during handshake"))?;

        let device_id = hello.device_id;
        let caps = hello.caps.unwrap_or_default();
        let supports_embeddings = caps.supports_embeddings;
        let default_sampling = caps.default_sampling;
        // Seed the connection table and the scheduler from the handshake:
        // a request arriving before the worker's first DeviceStatus must
        // already see its installed models instead of "no worker".
        let status = DeviceStatus {
            device_id: device_id.clone(),
            installed_models: caps.installed_models,
            battery_percent: 100,
            temp_c: 30.0,
            backend: caps.backend,
            ..DeviceStatus::default()
        };
        apply_status(&mut *self.scheduler.lock().await, &status);
        tracing::info!(%device_id, client = %hello.client_name, "worker connected");
        // A reconnect replaces the previous handle for the same device; the
        // returned id lets the old read loop detect that it was replaced.
        let cancel = CancellationToken::new();
        let connection_id = self
            .connections
            .register(
                device_id.clone(),
                WorkerHandle {
                    tx,
                    status,
                    supports_embeddings,
                    default_sampling,
                    last_seen: Instant::now(),
                    pending: HashMap::new(),
                    connection_id: 0,
                    cancel: cancel.clone(),
                },
            )
            .await;

        let connections = self.connections.clone();
        let scheduler = self.scheduler.clone();
        let pull = self.pull.clone();
        let registry = self.registry.clone();
        tokio::spawn(async move {
            read_loop(
                inbound,
                device_id.clone(),
                connections.clone(),
                scheduler.clone(),
                pull,
                registry,
                cancel,
            )
            .await;
            // Only the live connection may unregister: a rapid reconnect
            // replaces the handle, and the old stream ending must not tear
            // the new session down.
            if connections
                .unregister_current(&device_id, connection_id)
                .await
            {
                scheduler.lock().await.remove_worker(&device_id);
                tracing::info!(%device_id, "worker disconnected");
            } else {
                tracing::debug!(%device_id, "replaced worker connection closed");
            }
        });

        Ok(Response::new(Box::pin(ReceiverStream::new(rx).map(Ok))))
    }
}

/// Pump inbound worker frames until the connection ends, goes silent or is
/// replaced by a newer connection.
async fn read_loop(
    mut inbound: Streaming<WorkerMessage>,
    device_id: String,
    connections: ConnectionManager,
    scheduler: Arc<Mutex<Scheduler>>,
    pull: Option<ModelPull>,
    registry: Arc<StdMutex<DeviceRegistry>>,
    cancel: CancellationToken,
) {
    loop {
        let message = tokio::select! {
            _ = cancel.cancelled() => break,
            result = tokio::time::timeout(IDLE_TIMEOUT, inbound.message()) => match result {
                Ok(Ok(Some(message))) => message,
                Ok(Ok(None)) | Ok(Err(_)) | Err(_) => break,
            },
        };

        if message.request_id.is_empty() {
            match &message.body {
                Some(worker_message::Body::Heartbeat(_)) => connections.touch(&device_id).await,
                Some(worker_message::Body::Status(status)) => {
                    connections.update_status(&device_id, status.clone()).await;
                    apply_status(&mut *scheduler.lock().await, status);
                }
                // A second handshake is a protocol violation.
                Some(worker_message::Body::Hello(_)) => break,
                // Phone-initiated repository access and model pulls.
                Some(worker_message::Body::RepoListRequest(_)) => {
                    if let Some(pull) = &pull {
                        send_repo_models(&connections, &device_id, pull, "").await;
                    }
                }
                Some(worker_message::Body::ModelWanted(wanted)) => {
                    if let Some(pull) = &pull {
                        handle_model_wanted(
                            &connections,
                            &device_id,
                            &wanted.model_id,
                            pull.clone(),
                            registry.clone(),
                        )
                        .await;
                    }
                }
                _ => {}
            }
        } else {
            connections.deliver(&device_id, message).await;
        }
    }
}

/// Feed a worker status snapshot into the scheduler pool.
fn apply_status(scheduler: &mut Scheduler, status: &DeviceStatus) {
    let mut info = scheduler
        .worker(&status.device_id)
        .cloned()
        .unwrap_or_else(|| WorkerInfo::new(status.device_id.clone(), status.device_id.clone()));
    info.online = true;
    info.installed_models = status.installed_models.clone();
    info.active_model = (!status.active_model.is_empty()).then(|| status.active_model.clone());
    info.queue_depth = status.queue_depth;
    info.battery_percent = status.battery_percent;
    info.temp_c = status.temp_c;
    info.tokens_per_sec = status.tokens_per_sec;
    info.backend = match v1::Backend::try_from(status.backend) {
        Ok(v1::Backend::Vulkan) => WorkerBackend::Vulkan,
        Ok(v1::Backend::Metal) => WorkerBackend::Metal,
        Ok(v1::Backend::Qnn) => WorkerBackend::Qnn,
        Ok(v1::Backend::Coreml) => WorkerBackend::CoreMl,
        _ => WorkerBackend::Cpu,
    };
    scheduler.upsert_worker(info);
}

fn random_nonce() -> Vec<u8> {
    let mut nonce = [0u8; 16];
    rand::rng().fill_bytes(&mut nonce);
    nonce.to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::{ReportedDevice, WorkerHandle};
    use crate::control::nodes::registry::DeviceEntry;
    use bicycle_protocol::v1::Capabilities;
    use bicycle_protocol::v1::FinishReason;
    use bicycle_protocol::v1::GenEvent;
    use bicycle_protocol::v1::GenFinished;
    use bicycle_protocol::v1::Token;
    use bicycle_protocol::v1::{DeviceStatus, Hello, WorkerMessage, gen_event, worker_message};
    use std::{
        collections::HashMap,
        net::SocketAddr,
        time::{Duration, Instant},
    };
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn terminal_frames() {
        let finished = WorkerMessage::event(
            "r1",
            2,
            worker_message::Body::GenEvent(GenEvent {
                event: Some(gen_event::Event::Finished(GenFinished {
                    prompt_tokens: 3,
                    completion_tokens: 2,
                    ttft_ms: 1.0,
                    decode_ms: 2.0,
                    finish_reason: FinishReason::Stop as i32,
                })),
            }),
        );
        assert!(is_terminal(&finished));

        let token = WorkerMessage::event(
            "r1",
            1,
            worker_message::Body::GenEvent(GenEvent {
                event: Some(gen_event::Event::Token(Token {
                    token_id: 7,
                    text: "hi".into(),
                })),
            }),
        );
        assert!(!is_terminal(&token));
    }

    #[test]
    fn reported_device_fills_an_entry_and_keeps_old_values() {
        let hello = Hello {
            client_name: "Pixel 8".into(),
            caps: Some(Capabilities {
                platform: "android".into(),
                os_version: "Android 14 (SDK 34)".into(),
                device_model: "Pixel 8".into(),
                app_version: "0.1.0 (1)".into(),
                default_model: "qwen2.5-7b".into(),
                ..Capabilities::default()
            }),
            ..Hello::default()
        };
        let mut entry = DeviceEntry {
            id: "phone-1".into(),
            name: String::new(),
            fingerprint: String::new(),
            token: "secret".into(),
            platform: Some("android".into()),
            model: None,
            os_version: None,
            app_version: None,
            default_model: None,
            last_addr: None,
            last_seen: None,
            name_locked: false,
        };
        ReportedDevice::from_hello(&hello).apply_to(&mut entry);
        assert_eq!(entry.platform.as_deref(), Some("android"));
        assert_eq!(entry.model.as_deref(), Some("Pixel 8"));
        assert_eq!(entry.os_version.as_deref(), Some("Android 14 (SDK 34)"));
        assert_eq!(entry.app_version.as_deref(), Some("0.1.0 (1)"));
        assert_eq!(entry.default_model.as_deref(), Some("qwen2.5-7b"));

        // A Hello without caps must not erase what the router already knows.
        let bare = Hello {
            client_name: "Pixel 8".into(),
            ..Hello::default()
        };
        ReportedDevice::from_hello(&bare).apply_to(&mut entry);
        assert_eq!(entry.model.as_deref(), Some("Pixel 8"));
        assert_eq!(entry.os_version.as_deref(), Some("Android 14 (SDK 34)"));
        assert_eq!(entry.default_model.as_deref(), Some("qwen2.5-7b"));
    }

    #[test]
    fn hello_keeps_a_name_set_from_the_pc_console() {
        let hello = Hello {
            client_name: "Phone name".into(),
            caps: Some(Capabilities {
                platform: "android".into(),
                ..Capabilities::default()
            }),
            ..Hello::default()
        };
        let mut entry = DeviceEntry {
            id: "phone-1".into(),
            name: "My Phone".into(),
            fingerprint: String::new(),
            token: "secret".into(),
            platform: None,
            model: None,
            os_version: None,
            app_version: None,
            default_model: None,
            last_addr: None,
            last_seen: None,
            name_locked: true,
        };
        merge_hello(&mut entry, &hello, None);
        assert_eq!(entry.name, "My Phone", "a PC-side rename wins");
        assert_eq!(entry.platform.as_deref(), Some("android"));
        assert!(entry.last_seen.is_some());
        assert!(entry.last_addr.is_none());

        // Without the lock the worker's name is adopted again.
        entry.name_locked = false;
        merge_hello(
            &mut entry,
            &hello,
            Some("192.168.1.20:54321".parse().unwrap()),
        );
        assert_eq!(entry.name, "Phone name");
        assert_eq!(entry.last_addr.as_deref(), Some("192.168.1.20:54321"));
    }

    #[tokio::test]
    async fn a_replaced_connection_is_cancelled() {
        let connections = ConnectionManager::new();
        let handle = |tx, cancel| WorkerHandle {
            tx,
            status: DeviceStatus::default(),
            supports_embeddings: false,
            default_sampling: None,
            last_seen: Instant::now(),
            pending: HashMap::new(),
            connection_id: 0,
            cancel,
        };

        let first_cancel = CancellationToken::new();
        let (first_tx, _first_rx) = mpsc::channel(1);
        connections
            .register("phone".into(), handle(first_tx, first_cancel.clone()))
            .await;
        assert!(!first_cancel.is_cancelled());

        let (second_tx, _second_rx) = mpsc::channel(1);
        connections
            .register("phone".into(), handle(second_tx, CancellationToken::new()))
            .await;
        assert!(
            first_cancel.is_cancelled(),
            "the replaced read loop must stop mutating shared state"
        );
    }

    #[tokio::test]
    async fn a_replaced_connection_cannot_unregister_its_successor() {
        let connections = ConnectionManager::new();
        let handle = |tx| WorkerHandle {
            tx,
            status: DeviceStatus::default(),
            supports_embeddings: false,
            default_sampling: None,
            last_seen: Instant::now(),
            pending: HashMap::new(),
            connection_id: 0,
            cancel: CancellationToken::new(),
        };

        let (first_tx, _first_rx) = mpsc::channel(1);
        let first = connections.register("phone".into(), handle(first_tx)).await;
        let (second_tx, _second_rx) = mpsc::channel(1);
        let second = connections
            .register("phone".into(), handle(second_tx))
            .await;
        assert_ne!(first, second);

        // The old read loop ending must leave the live connection alone.
        assert!(!connections.unregister_current("phone", first).await);
        assert!(connections.is_online("phone").await);

        assert!(connections.unregister_current("phone", second).await);
        assert!(!connections.is_online("phone").await);
    }

    #[test]
    fn replay_cache_rejects_duplicates_and_expires() {
        let ttl = Duration::from_secs(10);
        let mut cache = ReplayCache::new(ttl, 2);
        let now = Instant::now();

        assert!(cache.check("d1", b"a", now));
        assert!(!cache.check("d1", b"a", now), "same nonce is a replay");
        assert!(cache.check("d1", b"b", now));
        // Other devices are independent.
        assert!(cache.check("d2", b"a", now));
        // Capacity is bounded: the oldest nonce is forgotten...
        assert!(cache.check("d1", b"c", now));
        assert!(cache.check("d1", b"a", now));
        // ...but age always wins.
        assert!(cache.check("d1", b"c", now + ttl + Duration::from_secs(1)));
    }

    #[test]
    fn replay_cache_stays_bounded_across_devices() {
        let mut cache = ReplayCache::new(Duration::from_secs(60), 2);
        let now = Instant::now();
        for i in 0..(MAX_TRACKED_DEVICES + 10) {
            assert!(cache.check(&format!("d{i}"), b"n", now));
        }
        assert!(cache.seen.len() <= MAX_TRACKED_DEVICES);
    }

    #[test]
    fn failure_keys_are_per_peer() {
        let a: SocketAddr = "192.168.1.10:5000".parse().unwrap();
        let b: SocketAddr = "192.168.1.20:5000".parse().unwrap();
        assert_ne!(failure_key("phone", Some(a)), failure_key("phone", Some(b)));
        assert_eq!(failure_key("phone", Some(a)), failure_key("phone", Some(a)));
        assert_eq!(failure_key("phone", None), "phone");
    }
}

#[cfg(test)]
mod sampling_patch_tests {
    use super::*;

    #[tokio::test]
    async fn device_sampling_patch_persists_merges_and_validates() {
        let dir = std::env::temp_dir().join(format!(
            "bicycle-sampling-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("device-sampling.json");

        let mgr = ConnectionManager::default();
        mgr.load_sampling_patches(path.clone());
        assert!(mgr.default_sampling("dev-1").await.is_none());

        mgr.set_sampling_patch(
            "dev-1",
            SamplingPatch {
                temperature: Some(0.3),
                max_tokens: Some(1024),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let merged = mgr.default_sampling("dev-1").await.unwrap();
        assert!((merged.temperature - 0.3).abs() < 1e-6);
        assert_eq!(merged.max_tokens, 1024);
        assert!(mgr.sampling_patch("dev-1").top_p.is_none());

        // A fresh manager loading the same file sees the persisted patch.
        let reloaded = ConnectionManager::default();
        reloaded.load_sampling_patches(path);
        assert_eq!(
            reloaded.sampling_patch("dev-1"),
            mgr.sampling_patch("dev-1")
        );

        assert!(
            mgr.set_sampling_patch(
                "dev-1",
                SamplingPatch {
                    temperature: Some(9.0),
                    ..Default::default()
                }
            )
            .await
            .is_err()
        );
        // Clearing removes the patch from disk and memory.
        mgr.set_sampling_patch("dev-1", SamplingPatch::default())
            .await
            .unwrap();
        let cleared = ConnectionManager::default();
        cleared.load_sampling_patches(dir.join("device-sampling.json"));
        assert!(cleared.sampling_patch("dev-1").is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
