//! Worker link: the gRPC endpoint phone workers dial into, plus the live
//! connection table the rest of the router uses to reach them.
//!
//! One long-lived bidirectional stream (`Connect`) carries every logical
//! request; frames are correlated by `request_id` (see
//! `docs/worker-protocol.md` §4–§5).

use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use bicycle_protocol::{
    manifest::{ModelManifest, SourceKind},
    session::new_request_id,
    state::Backend as WorkerBackend,
    v1::{
        self, DeviceStatus, Hello, HelloAck, ModelInfo, RepoModel, RepoModels, RouterMessage,
        StopRequest, SyncRequest, WorkerMessage, gen_event, router_message, router_server::Router,
        worker_message,
    },
    version::PROTOCOL_VERSION,
};
use rand::RngCore;
use tokio::sync::{Mutex, mpsc};
use tokio_stream::{StreamExt as _, wrappers::ReceiverStream};
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status, Streaming};

use crate::{
    config::PairingApproval,
    control::downloader::{DownloadError, DownloadManager, DownloadState},
    control::pairing::{
        PairingError, PairingManager, PairingRequest, TOKEN_BYTES, constant_time_eq, now_unix,
        random_hex,
    },
    control::registry::{DeviceEntry, DeviceRegistry},
    control::repo::ModelRepository,
    control::scheduler::{Scheduler, WorkerInfo, WorkerLease},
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
const PC_DOWNLOAD_WAIT: Duration = Duration::from_secs(3600);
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
struct PendingRequest {
    tx: mpsc::Sender<WorkerMessage>,
    /// Read when cancel/switch semantics land.
    #[allow(dead_code)]
    kind: RequestKind,
}

/// Live state of one connected worker.
#[derive(Debug)]
struct WorkerHandle {
    tx: mpsc::Sender<RouterMessage>,
    status: DeviceStatus,
    /// Whether the engine reported an embedding backend in `Hello.caps`.
    supports_embeddings: bool,
    last_seen: Instant,
    pending: HashMap<String, PendingRequest>,
    /// Monotonic id of this connection. A reconnect replaces the entry, and
    /// the replaced connection must not unregister its successor when its
    /// read loop finally ends.
    connection_id: u64,
    /// Cancelled when a newer connection for the same device replaces this
    /// one, so the old read loop stops mutating shared state.
    cancel: CancellationToken,
}

/// Handle to every currently connected worker, shared by the gRPC service and
/// the HTTP layer.
#[derive(Debug, Clone, Default)]
pub struct ConnectionManager {
    inner: Arc<Mutex<HashMap<String, WorkerHandle>>>,
    next_connection_id: Arc<AtomicU64>,
}

impl ConnectionManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert (or replace) a worker connection; returns its connection id.
    ///
    /// A replaced connection is cancelled first: its read loop must not keep
    /// delivering frames or updating status under the same device id.
    async fn register(&self, device_id: String, mut handle: WorkerHandle) -> u64 {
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
    async fn unregister_current(&self, device_id: &str, connection_id: u64) -> bool {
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
    pub fn test(frames: Vec<WorkerMessage>) -> Self {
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
pub fn is_terminal(message: &WorkerMessage) -> bool {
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

/// Router-side repository access for `ModelWanted` / `RepoListRequest`.
#[derive(Debug, Clone)]
pub struct ModelPull {
    pub repo: Arc<ModelRepository>,
    pub downloads: DownloadManager,
    /// Host to fall back to when the requesting device's address is unknown.
    pub advertise_host: String,
    /// Port of the router HTTP server (the model file server).
    pub port: u16,
}

impl ModelPull {
    /// Base URL of the file server as seen from `peer`.
    ///
    /// The address that routes to the device is used instead of the advertised
    /// host, so a download URL is always reachable from the device that asked
    /// for it (e.g. the Wi-Fi address, not a WSL/VPN adapter's).
    fn base_url_for(&self, peer: Option<SocketAddr>) -> String {
        let host = peer
            .and_then(local_ip_towards)
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| self.advertise_host.clone());
        format!("http://{host}:{}", self.port)
    }
}

/// Local IP the OS would use to reach `peer` (no packet is sent).
fn local_ip_towards(peer: SocketAddr) -> Option<IpAddr> {
    let bind: SocketAddr = if peer.is_ipv4() {
        "0.0.0.0:0".parse().ok()?
    } else {
        "[::]:0".parse().ok()?
    };
    let socket = std::net::UdpSocket::bind(bind).ok()?;
    socket.connect(peer).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

/// Manifest sources as the phone sees them: lowercase kind, sorted by
/// priority (the order the PC downloader tries them in).
fn repo_sources(manifest: &ModelManifest) -> Vec<v1::ModelSource> {
    let mut sources: Vec<_> = manifest.sources.iter().collect();
    sources.sort_by_key(|source| source.priority);
    sources
        .into_iter()
        .map(|source| v1::ModelSource {
            kind: match source.kind {
                SourceKind::Lan => "lan",
                SourceKind::Hf => "hf",
                SourceKind::Local => "local",
            }
            .to_owned(),
            url: source.url.clone(),
            priority: source.priority,
        })
        .collect()
}

/// Push the current repository listing to one worker.
async fn send_repo_models(
    connections: &ConnectionManager,
    device_id: &str,
    pull: &ModelPull,
    error: &str,
) {
    let installed = connections
        .status(device_id)
        .await
        .map(|status| status.installed_models)
        .unwrap_or_default();
    let models = pull
        .repo
        .list()
        .into_iter()
        .map(|manifest| {
            let job = pull.downloads.get(&manifest.id);
            RepoModel {
                id: manifest.id.clone(),
                display_name: manifest.display_name.clone(),
                quant: manifest.quant.clone().unwrap_or_default(),
                size_bytes: manifest.size_bytes,
                n_ctx_max: manifest.n_ctx_max,
                n_ctx_default: manifest.n_ctx_default.unwrap_or(0),
                downloaded: pull.repo.is_downloaded(&manifest),
                installed: installed.iter().any(|id| id == &manifest.id),
                download_state: job
                    .as_ref()
                    .map(|job| job.state.as_str().to_owned())
                    .unwrap_or_default(),
                download_error: job.and_then(|job| job.error).unwrap_or_default(),
                sources: repo_sources(&manifest),
            }
        })
        .collect();
    let models = RepoModels {
        models,
        error: error.to_owned(),
    };
    if !connections
        .send_session(device_id, router_message::Body::RepoModels(models))
        .await
    {
        tracing::debug!(%device_id, "cannot push the repository listing to the worker");
    }
}

/// A phone asked for a model: sync it now, or download it on the PC first.
async fn handle_model_wanted(
    connections: &ConnectionManager,
    device_id: &str,
    model_id: &str,
    pull: ModelPull,
    registry: Arc<StdMutex<DeviceRegistry>>,
) {
    let Some(manifest) = pull.repo.get(model_id) else {
        send_repo_models(
            connections,
            device_id,
            &pull,
            &format!("model {model_id:?} not found"),
        )
        .await;
        return;
    };

    if pull.repo.is_downloaded(&manifest) {
        push_sync(connections, device_id, manifest, &pull, &registry).await;
        return;
    }

    // Not on the PC yet: start the repository download, then sync the file to
    // the phone as soon as it is complete.
    if !pull.downloads.is_active(&manifest.id) {
        match pull.downloads.start(manifest.clone()) {
            Ok(_)
            | Err(DownloadError::AlreadyActive(_))
            | Err(DownloadError::AlreadyPresent(_)) => {}
            Err(err) => {
                send_repo_models(connections, device_id, &pull, &err.to_string()).await;
                return;
            }
        }
    }
    send_repo_models(connections, device_id, &pull, "").await;

    let connections = connections.clone();
    let device_id = device_id.to_owned();
    tokio::spawn(async move {
        let deadline = Instant::now() + PC_DOWNLOAD_WAIT;
        loop {
            if pull.repo.is_downloaded(&manifest) {
                break;
            }
            if matches!(
                pull.downloads.get(&manifest.id).map(|job| job.state),
                Some(DownloadState::Failed | DownloadState::Cancelled)
            ) {
                send_repo_models(&connections, &device_id, &pull, "the PC download failed").await;
                return;
            }
            if Instant::now() >= deadline {
                send_repo_models(
                    &connections,
                    &device_id,
                    &pull,
                    "timed out waiting for the PC download",
                )
                .await;
                return;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        send_repo_models(&connections, &device_id, &pull, "").await;
        push_sync(&connections, &device_id, manifest, &pull, &registry).await;
    });
}

/// Send one `SyncRequest` to the worker and drain its progress frames.
async fn push_sync(
    connections: &ConnectionManager,
    device_id: &str,
    manifest: ModelManifest,
    pull: &ModelPull,
    registry: &StdMutex<DeviceRegistry>,
) {
    let (token, peer) = {
        let registry = registry.lock().expect("registry poisoned");
        match registry.get(device_id) {
            Some(device) => (
                Some(device.token.clone()),
                device
                    .last_addr
                    .as_deref()
                    .and_then(|addr| addr.parse().ok()),
            ),
            None => (None, None),
        }
    };
    let Some(token) = token else {
        send_repo_models(
            connections,
            device_id,
            pull,
            &format!("device {device_id:?} is not paired"),
        )
        .await;
        return;
    };

    let request = SyncRequest {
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
        wifi_only: false,
        charging_only: false,
        download_url: format!(
            "{}/models/{}/{}",
            pull.base_url_for(peer),
            manifest.id,
            manifest.file
        ),
        download_token: token,
        mirror_urls: crate::control::models::repo::mirror_urls(&manifest),
    };

    match connections
        .dispatch(
            device_id,
            RequestKind::Sync,
            router_message::Body::Sync(request),
        )
        .await
    {
        Ok(mut generation) => {
            // The generation must stay alive until the transfer ends: dropping
            // it sends Stop and cancels the sync.
            tokio::spawn(async move { while generation.next().await.is_some() {} });
        }
        Err(err) => {
            send_repo_models(connections, device_id, pull, &err.to_string()).await;
        }
    }
}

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
struct ReportedDevice {
    platform: Option<String>,
    model: Option<String>,
    os_version: Option<String>,
    app_version: Option<String>,
    default_model: Option<String>,
}

impl ReportedDevice {
    fn from_hello(hello: &Hello) -> Self {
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
    fn apply_to(&self, entry: &mut DeviceEntry) {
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
    seen: HashMap<String, VecDeque<(Vec<u8>, Instant)>>,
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
pub fn apply_status(scheduler: &mut Scheduler, status: &DeviceStatus) {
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
    use bicycle_protocol::v1::{Capabilities, FinishReason, GenEvent, GenFinished, Token};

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
    fn local_ip_towards_loopback_is_loopback() {
        let ip = super::local_ip_towards("127.0.0.1:9".parse().unwrap()).unwrap();
        assert!(ip.is_loopback());
    }

    #[test]
    fn repo_sources_are_sorted_and_named() {
        let manifest: ModelManifest = serde_json::from_value(serde_json::json!({
            "id": "m1",
            "display_name": "Model 1",
            "file": "m1.gguf",
            "size_bytes": 10,
            "sha256": "0".repeat(64),
            "n_ctx_max": 4096,
            "sources": [
                { "kind": "hf", "url": "https://example.com/m1.gguf", "priority": 2 },
                { "kind": "lan", "url": "http://pc.local:8080/m1.gguf", "priority": 0 },
                { "kind": "local", "url": "D:/models/m1.gguf", "priority": 1 }
            ]
        }))
        .unwrap();
        let sources = repo_sources(&manifest);
        let kinds: Vec<_> = sources.iter().map(|source| source.kind.as_str()).collect();
        assert_eq!(kinds, ["lan", "local", "hf"]);
        assert_eq!(sources[0].url, "http://pc.local:8080/m1.gguf");
        assert_eq!(sources[0].priority, 0);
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
