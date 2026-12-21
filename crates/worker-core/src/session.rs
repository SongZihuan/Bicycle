//! Worker-side session: connects to the router, performs the handshake,
//! keeps the heartbeat and dispatches router requests to the runner.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
    },
    time::Duration,
};

use bicycle_protocol::{
    config::{KvType, LoadConfig},
    session::DedupeWindow,
    v1::{
        Backend, Capabilities, DeviceStatus, Heartbeat, Hello, RepoModels, RouterMessage,
        RuntimeState, WorkerMessage, router_client::RouterClient, router_message, worker_message,
    },
    version::PROTOCOL_VERSION,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tonic::Streaming;

use crate::{
    engine::Engine,
    runner::{DispatchError, RunnerHandle},
    store::ModelStore,
    sync::{ProgressSink, run_sync},
};

/// Handshake must finish within this window.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// A connect attempt to a stale address gives up after this long.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// HTTP/2 ping interval: notices a router that vanished without a FIN.
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
/// A router that does not answer a keepalive ping is considered gone.
pub const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(10);
/// Buffered outbound frames.
pub const FRAME_CAPACITY: usize = 64;
/// Queued runner commands.
pub const RUNNER_QUEUE: usize = 4;
/// Reconnect backoff bounds when the session drops.
pub const RECONNECT_MIN: Duration = Duration::from_secs(1);
pub const RECONNECT_MAX: Duration = Duration::from_secs(30);
/// Retried request ids remembered (protocol §7.3: 256 ids / 10 minutes).
pub const DEDUPE_CAPACITY: usize = 256;
pub const DEDUPE_TTL: Duration = Duration::from_secs(600);

/// Snapshot of the worker's link to the router, for the UI.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkSnapshot {
    pub online: bool,
    /// Last connection error; empty after a successful handshake.
    pub last_error: String,
    /// Consecutive failed attempts since the last successful handshake.
    pub failed_attempts: u32,
    /// Unix ms of the next scheduled reconnect (0 = not waiting).
    pub retry_at_unix_ms: u64,
}

/// Shared view of whether the worker is currently connected to the router.
///
/// The Android service reads it through the JNI status snapshot to tell
/// "connected" apart from "reconnecting while the PC is down", and to explain
/// why a reconnect keeps failing.
#[derive(Debug, Clone, Default)]
pub struct LinkStatus(Arc<Mutex<LinkSnapshot>>);

impl LinkStatus {
    pub fn is_online(&self) -> bool {
        self.snapshot().online
    }

    /// Copy of the current state (cheap; taken once per UI tick).
    pub fn snapshot(&self) -> LinkSnapshot {
        self.0.lock().expect("link status poisoned").clone()
    }

    /// Handshake finished: the link is up and past errors are stale.
    fn connected(&self) {
        let mut state = self.0.lock().expect("link status poisoned");
        state.online = true;
        state.last_error.clear();
        state.failed_attempts = 0;
        state.retry_at_unix_ms = 0;
    }

    /// The stream ended; the next attempt is counted only when it fails.
    fn disconnected(&self) {
        let mut state = self.0.lock().expect("link status poisoned");
        state.online = false;
        state.retry_at_unix_ms = 0;
    }

    /// One connect/reconnect attempt failed.
    fn failed(&self, error: &str) {
        let mut state = self.0.lock().expect("link status poisoned");
        state.online = false;
        state.failed_attempts = state.failed_attempts.saturating_add(1);
        state.last_error = error.to_owned();
    }

    /// The backoff sleep started: the UI can count down to the next attempt.
    fn retry_scheduled(&self, delay: Duration) {
        let mut state = self.0.lock().expect("link status poisoned");
        state.retry_at_unix_ms = now_ms().saturating_add(delay.as_millis() as u64);
    }
}

/// Latest model repository listing pushed by the router.
///
/// The Android UI reads it through the JNI status snapshot to render the
/// repository browser and its download buttons.
#[derive(Debug, Clone, Default)]
pub struct RepoModelsState(Arc<Mutex<Option<RepoModels>>>);

impl RepoModelsState {
    pub fn get(&self) -> Option<RepoModels> {
        self.0.lock().expect("repo models poisoned").clone()
    }

    fn set(&self, models: RepoModels) {
        *self.0.lock().expect("repo models poisoned") = Some(models);
    }
}

/// Basic device facts the app reports when it registers with the router.
///
/// Everything is collected automatically by the platform layer (see the
/// Android `DeviceInfo`); the user never has to type it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceProfile {
    /// OS family: `android`, `ios`, `windows`, `linux`, `macos`.
    pub platform: String,
    /// Human-readable OS version, e.g. `Android 14 (SDK 34)`.
    pub os_version: String,
    /// Marketing model name, e.g. `Pixel 8`.
    pub device_model: String,
    pub manufacturer: String,
    /// App version, e.g. `0.1.0 (1)`.
    pub app_version: String,
    /// Primary CPU ABI, e.g. `arm64-v8a`.
    pub cpu_abi: String,
}

/// Everything the worker needs to join a router.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    /// gRPC endpoint, e.g. `http://192.168.1.10:8444`.
    pub endpoint: String,
    pub device_id: String,
    /// Long-lived token from a previous pairing.
    pub device_token: String,
    /// Short-lived secret from the QR code (first contact only).
    pub pairing_secret: String,
    /// The endpoint was adopted from LAN discovery rather than the QR code or
    /// a pasted link; the router may ask its console to approve the pairing.
    pub discovered: bool,
    /// Ask to pair without a pairing secret: the router's console confirms
    /// the device instead (discovery pairing only).
    pub pair_request: bool,
    /// TLS certificate fingerprint to pin; `None` connects in plaintext.
    pub tls_fingerprint: Option<String>,
    pub client_name: String,
    /// Device identity reported in `Hello.caps`.
    pub device: DeviceProfile,
    /// Free RAM at start-up, bytes (0 = unknown).
    pub ram_free_bytes: u64,
    /// Free disk in the model directory, bytes (0 = unknown).
    pub disk_free_bytes: u64,
    /// Compute backend the engine will use.
    pub backend: Backend,
    /// Largest context the device can hold (0 = unknown).
    pub max_context: u32,
    /// llama.cpp build string, when known.
    pub llama_cpp_build: String,
    /// Models present on the phone's disk (from `ModelStore`).
    pub installed_models: Vec<String>,
    /// Directory holding synced models; empty disables `SyncRequest`.
    pub model_dir: PathBuf,
    /// Where the router-issued device token is persisted after the first
    /// Hello. The platform reads it back on the next start.
    pub device_token_file: Option<PathBuf>,
    /// Disk quota for synced models, bytes.
    pub quota_bytes: u64,
    /// The app's chosen default model (e.g. from the phone settings). Takes
    /// precedence over the model store's last-active model when reported to
    /// the router in `Hello.caps.default_model`.
    pub default_model: String,
    /// Reconnect with exponential backoff when the session drops
    /// (phones should; one-shot desktop tests usually do not).
    pub reconnect: bool,
    pub battery_percent: u32,
    pub temp_c: f32,
    /// Optional local listener for model-sync progress (the Android app drives
    /// its download notification from it). The router still gets the frames.
    pub sync_progress: ProgressSink,
}

impl SessionConfig {
    pub fn new(
        endpoint: impl Into<String>,
        device_id: impl Into<String>,
        device_token: impl Into<String>,
        client_name: impl Into<String>,
    ) -> Self {
        Self {
            endpoint: endpoint.into(),
            device_id: device_id.into(),
            device_token: device_token.into(),
            pairing_secret: String::new(),
            discovered: false,
            pair_request: false,
            tls_fingerprint: None,
            client_name: client_name.into(),
            device: DeviceProfile::default(),
            ram_free_bytes: 0,
            disk_free_bytes: 0,
            backend: Backend::Cpu,
            max_context: 0,
            llama_cpp_build: String::new(),
            installed_models: Vec::new(),
            model_dir: PathBuf::new(),
            device_token_file: None,
            quota_bytes: 20 << 30,
            default_model: String::new(),
            reconnect: false,
            battery_percent: 100,
            temp_c: 30.0,
            sync_progress: ProgressSink::default(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("invalid endpoint: {0}")]
    Config(String),
    #[error("transport: {0}")]
    Transport(#[from] tonic::transport::Error),
    #[error("grpc: {0}")]
    Status(#[from] tonic::Status),
    #[error("handshake failed: {0}")]
    Handshake(String),
    #[error("router closed the session")]
    Disconnected,
}

/// One worker session over a single `Connect` stream.
pub struct Session {
    config: SessionConfig,
    runner: RunnerHandle,
    /// Phone model store, shared with sync tasks; `None` disables sync.
    store: Option<Arc<Mutex<ModelStore>>>,
    /// Models installed on the phone (config value plus completed syncs).
    installed: Arc<Mutex<Vec<String>>>,
    /// Recently handled request ids: a retry is answered, not re-run.
    dedupe: DedupeWindow,
    /// Cancellation tokens of in-flight syncs, keyed by request id.
    sync_cancels: Arc<Mutex<HashMap<String, CancellationToken>>>,
    /// Model id of the sync task in flight; only one sync runs at a time
    /// (one `.part` writer per model file, per the protocol design).
    syncing: Arc<Mutex<Option<String>>>,
    /// Whether the gRPC session is currently established.
    link: LinkStatus,
    /// Latest repository listing received from the router.
    repo_models: RepoModelsState,
    /// Frames queued by the platform UI (repository listing, `ModelWanted`).
    commands_tx: mpsc::Sender<WorkerMessage>,
    commands_rx: mpsc::Receiver<WorkerMessage>,
}

impl Session {
    pub fn new(config: SessionConfig, engine: Box<dyn Engine>) -> Self {
        let store = if config.model_dir.as_os_str().is_empty() {
            None
        } else {
            match ModelStore::open(config.model_dir.clone(), config.quota_bytes) {
                Ok(store) => Some(Arc::new(Mutex::new(store))),
                Err(err) => {
                    tracing::warn!(%err, dir = %config.model_dir.display(), "model store unavailable; sync disabled");
                    None
                }
            }
        };
        let installed = {
            let mut models = config.installed_models.clone();
            if let Some(store) = &store {
                // Models synced in an earlier run are Present in state.json.
                for record in store.lock().expect("model store poisoned").iter() {
                    if record.state == bicycle_protocol::state::DiskState::Present
                        && !models.contains(&record.id)
                    {
                        models.push(record.id.clone());
                    }
                }
            }
            Arc::new(Mutex::new(models))
        };
        let (commands_tx, commands_rx) = mpsc::channel(FRAME_CAPACITY);
        Self {
            config,
            runner: RunnerHandle::spawn(engine, RUNNER_QUEUE),
            store,
            installed,
            dedupe: DedupeWindow::new(DEDUPE_CAPACITY, DEDUPE_TTL),
            sync_cancels: Arc::new(Mutex::new(HashMap::new())),
            syncing: Arc::new(Mutex::new(None)),
            link: LinkStatus::default(),
            repo_models: RepoModelsState::default(),
            commands_tx,
            commands_rx,
        }
    }

    /// Live connection state, shared with the caller (e.g. the Android UI).
    pub fn link_status(&self) -> LinkStatus {
        self.link.clone()
    }

    /// Latest repository listing, shared with the caller (e.g. the Android UI).
    pub fn repo_models_state(&self) -> RepoModelsState {
        self.repo_models.clone()
    }

    /// Queue a session-level frame for the router (e.g. `RepoListRequest`,
    /// `ModelWanted`). Frames sent while offline are delivered after the next
    /// successful handshake.
    pub fn command_sender(&self) -> mpsc::Sender<WorkerMessage> {
        self.commands_tx.clone()
    }

    /// Connect, handshake and serve requests until the connection ends.
    ///
    /// With [`SessionConfig::reconnect`] the session re-establishes the
    /// connection (1s..30s backoff) instead of returning after a drop. A
    /// clean stream close counts as a drop: the router restarting must not
    /// leave the phone idle until the service is restarted by hand.
    pub async fn run(mut self) -> Result<(), SessionError> {
        let mut backoff = RECONNECT_MIN;
        loop {
            let started = std::time::Instant::now();
            match self.run_once().await {
                Ok(()) => return Ok(()),
                Err(err) => {
                    // Kept for the UI even when this attempt is the last one.
                    self.link.failed(&err.to_string());
                    if !self.config.reconnect || is_permanent(&err) {
                        return Err(err);
                    }
                    // A session that was healthy long enough restarts the
                    // backoff; repeated failed connects keep backing off.
                    if started.elapsed() >= RECONNECT_MAX {
                        backoff = RECONNECT_MIN;
                    }
                    let delay = jittered(backoff);
                    self.link.retry_scheduled(delay);
                    tracing::warn!(
                        %err,
                        retry_in_ms = delay.as_millis() as u64,
                        "worker session lost; reconnecting"
                    );
                    tokio::time::sleep(delay).await;
                    backoff = (backoff * 2).min(RECONNECT_MAX);
                }
            }
        }
    }

    async fn run_once(&mut self) -> Result<(), SessionError> {
        let channel = self.connect_channel().await?;
        let mut client = RouterClient::new(channel);

        let (out_tx, out_rx) = mpsc::channel(FRAME_CAPACITY);
        // Queue the hello before starting the call: the router reads it before
        // it answers with response headers.
        out_tx
            .send(WorkerMessage::session(worker_message::Body::Hello(Hello {
                device_id: self.config.device_id.clone(),
                client_name: self.config.client_name.clone(),
                protocol_version: PROTOCOL_VERSION,
                client_nonce: nonce(),
                pairing_secret: self.config.pairing_secret.clone(),
                device_token: self.config.device_token.clone(),
                discovered: self.config.discovered,
                pair_request: self.config.pair_request,
                caps: Some(self.capabilities()),
            })))
            .await
            .map_err(|_| SessionError::Disconnected)?;

        let response = client.connect(ReceiverStream::new(out_rx)).await?;
        let mut inbound = response.into_inner();

        let (heartbeat_secs, issued_token) = self.handshake(&mut inbound).await?;
        self.link.connected();
        if let Some(token) = issued_token {
            self.adopt_issued_token(&token);
        }

        let heartbeat = tokio::spawn(heartbeat_loop(
            out_tx.clone(),
            self.config.device_id.clone(),
            Duration::from_secs(heartbeat_secs.max(1) as u64),
        ));

        // Initial status snapshot.
        let _ = out_tx
            .send(WorkerMessage::session(worker_message::Body::Status(
                self.device_status(),
            )))
            .await;

        let result = self.dispatch_loop(&mut inbound, &out_tx).await;
        self.link.disconnected();
        // The router can no longer cancel these: stop the downloads instead
        // of leaving orphan tasks writing into `.part` files.
        for cancel in self
            .sync_cancels
            .lock()
            .expect("sync cancels poisoned")
            .values()
        {
            cancel.cancel();
        }
        heartbeat.abort();
        result
    }

    /// Connect to the router, pinning the certificate when a fingerprint is
    /// configured.
    async fn connect_channel(&self) -> Result<tonic::transport::Channel, SessionError> {
        let Some(fingerprint) = &self.config.tls_fingerprint else {
            let endpoint = tonic::transport::Endpoint::from_shared(self.config.endpoint.clone())
                .map_err(|err| SessionError::Config(err.to_string()))?
                .connect_timeout(CONNECT_TIMEOUT)
                .http2_keep_alive_interval(KEEPALIVE_INTERVAL)
                .keep_alive_timeout(KEEPALIVE_TIMEOUT);
            return Ok(endpoint.connect().await?);
        };

        let (host, port) = split_endpoint(&self.config.endpoint)?;
        let tls = bicycle_protocol::tls::pinned_client_config(fingerprint)
            .map_err(|err| SessionError::Config(err.to_string()))?;
        let connector = tokio_rustls::TlsConnector::from(Arc::new(tls));
        // The URI scheme stays `http`: the connector below performs the TLS
        // handshake itself, and tonic rejects `https` URIs unless its own TLS
        // layer is configured.
        let endpoint = tonic::transport::Endpoint::from_shared(format!("http://{host}:{port}"))
            .map_err(|err| SessionError::Config(err.to_string()))?
            .connect_timeout(CONNECT_TIMEOUT)
            .http2_keep_alive_interval(KEEPALIVE_INTERVAL)
            .keep_alive_timeout(KEEPALIVE_TIMEOUT);

        let channel = endpoint
            .connect_with_connector(tower::service_fn(move |_uri| {
                let host = host.clone();
                let connector = connector.clone();
                async move {
                    let tcp = tokio::net::TcpStream::connect((host.as_str(), port)).await?;
                    let server_name = rustls::pki_types::ServerName::try_from(host.clone())
                        .map_err(|err| {
                            std::io::Error::new(std::io::ErrorKind::InvalidInput, err.to_string())
                        })?;
                    let stream = connector.connect(server_name, tcp).await?;
                    Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(stream))
                }
            }))
            .await?;
        Ok(channel)
    }

    async fn handshake(
        &self,
        inbound: &mut Streaming<RouterMessage>,
    ) -> Result<(u32, Option<String>), SessionError> {
        let ack = tokio::time::timeout(HELLO_TIMEOUT, inbound.message())
            .await
            .map_err(|_| SessionError::Handshake("hello timeout".into()))?
            .map_err(|err| SessionError::Handshake(err.to_string()))?
            .ok_or_else(|| SessionError::Handshake("router closed the stream".into()))?;

        let Some(router_message::Body::HelloAck(ack)) = ack.body else {
            return Err(SessionError::Handshake("expected hello ack".into()));
        };
        if ack.protocol_version != PROTOCOL_VERSION {
            return Err(SessionError::Handshake(format!(
                "protocol mismatch: router={}, worker={PROTOCOL_VERSION}",
                ack.protocol_version
            )));
        }
        tracing::info!(router = %ack.router_name, "connected to router");
        let issued = (!ack.issued_device_token.is_empty()).then_some(ack.issued_device_token);
        Ok((ack.heartbeat_secs, issued))
    }

    /// Adopt the token minted on first contact: persist it for the next start
    /// and use it for reconnects in this process. The pairing secret is spent
    /// once the router issues a token, so it must not be sent again.
    fn adopt_issued_token(&mut self, token: &str) {
        self.config.device_token = token.to_owned();
        self.config.pairing_secret.clear();
        self.persist_device_token(token);
    }

    /// Store the token minted on first contact so the next start reconnects
    /// without the (already rotated) pairing secret.
    fn persist_device_token(&self, token: &str) {
        let Some(path) = &self.config.device_token_file else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match std::fs::write(path, token) {
            Ok(()) => tracing::info!(path = %path.display(), "device token saved"),
            Err(err) => tracing::warn!(%err, path = %path.display(), "failed to save device token"),
        }
    }

    async fn dispatch_loop(
        &mut self,
        inbound: &mut Streaming<RouterMessage>,
        out_tx: &mpsc::Sender<WorkerMessage>,
    ) -> Result<(), SessionError> {
        // Once every UI-side sender is gone the command arm is disabled;
        // otherwise a closed channel would make the select spin.
        let mut commands_open = true;
        loop {
            let message = tokio::select! {
                incoming = inbound.message() => match incoming? {
                    Some(message) => message,
                    // The router closed the stream: with reconnect enabled
                    // this is retried by `run`, never treated as a clean end.
                    None => return Err(SessionError::Disconnected),
                },
                command = self.commands_rx.recv(), if commands_open => match command {
                    Some(frame) => {
                        if out_tx.send(frame).await.is_err() {
                            return Err(SessionError::Disconnected);
                        }
                        continue;
                    }
                    None => {
                        commands_open = false;
                        continue;
                    }
                },
            };
            let request_id = message.request_id;
            // A retried request must not run twice (sync/load/switch are not
            // idempotent on the worker). Stop frames reuse the target's id,
            // so they are exempt; the retry is answered and dropped.
            let is_stop = matches!(message.body, Some(router_message::Body::Stop(_)));
            if !is_stop
                && !request_id.is_empty()
                && self.dedupe.check(&request_id, std::time::Instant::now())
            {
                send_error(
                    out_tx,
                    &request_id,
                    bicycle_protocol::v1::ErrorCode::Protocol,
                    "duplicate request id",
                    false,
                )
                .await;
                continue;
            }
            match message.body {
                Some(router_message::Body::Generate(request)) => {
                    if self.runner.is_switching() {
                        send_error(
                            out_tx,
                            &request_id,
                            bicycle_protocol::v1::ErrorCode::ModelSwitching,
                            "a model switch is in progress",
                            true,
                        )
                        .await;
                    } else if let Err(err) = self
                        .runner
                        .generate(request_id.clone(), request, out_tx.clone())
                        .await
                    {
                        send_dispatch_error(out_tx, &request_id, &err).await;
                    }
                }
                Some(router_message::Body::Embed(request)) => {
                    if self.runner.is_switching() {
                        send_error(
                            out_tx,
                            &request_id,
                            bicycle_protocol::v1::ErrorCode::ModelSwitching,
                            "a model switch is in progress",
                            true,
                        )
                        .await;
                    } else if let Err(err) = self
                        .runner
                        .embed(request_id.clone(), request, out_tx.clone())
                        .await
                    {
                        send_dispatch_error(out_tx, &request_id, &err).await;
                    }
                }
                Some(router_message::Body::Stop(stop)) => {
                    let cancel = self
                        .sync_cancels
                        .lock()
                        .expect("sync cancels poisoned")
                        .get(&stop.target_request_id)
                        .cloned();
                    match cancel {
                        Some(token) => token.cancel(),
                        None => self.runner.stop(&stop.target_request_id),
                    }
                }
                Some(router_message::Body::Load(load)) => {
                    let options = load_config(load.options);
                    let model_id = load.model_id;
                    if let Err(err) = self
                        .runner
                        .load_with_options(request_id.clone(), model_id.clone(), options, out_tx.clone())
                        .await
                    {
                        send_dispatch_error(out_tx, &request_id, &err).await;
                    } else {
                        self.remember_default_model(&model_id);
                    }
                }
                Some(router_message::Body::Unload(_)) => {
                    if let Err(err) = self.runner.unload(request_id.clone(), out_tx.clone()).await {
                        send_dispatch_error(out_tx, &request_id, &err).await;
                    }
                }
                Some(router_message::Body::Switch(request)) => {
                    let model_id = request.model_id.clone();
                    if let Err(err) = self
                        .runner
                        .switch(request_id.clone(), request, out_tx.clone())
                        .await
                    {
                        send_dispatch_error(out_tx, &request_id, &err).await;
                    } else {
                        self.remember_default_model(&model_id);
                    }
                }
                Some(router_message::Body::Sync(request)) => match &self.store {
                    Some(store) => {
                        let model_id = request
                            .model
                            .as_ref()
                            .map(|model| model.id.clone())
                            .unwrap_or_default();
                        let busy = self
                            .syncing
                            .lock()
                            .expect("syncing model poisoned")
                            .is_some();
                        if busy {
                            send_error(
                                out_tx,
                                &request_id,
                                bicycle_protocol::v1::ErrorCode::SyncFailed,
                                "a model sync is already running",
                                true,
                            )
                            .await;
                        } else {
                            *self.syncing.lock().expect("syncing model poisoned") =
                                Some(model_id.clone());
                            let cancel = CancellationToken::new();
                            self.sync_cancels
                                .lock()
                                .expect("sync cancels poisoned")
                                .insert(request_id.clone(), cancel.clone());
                            let store = store.clone();
                            let installed = self.installed.clone();
                            let cancels = self.sync_cancels.clone();
                            let syncing = self.syncing.clone();
                            let out_tx = out_tx.clone();
                            let progress_sink = self.config.sync_progress.clone();
                            let base_status = self.device_status();
                            let id = request_id.clone();
                            tokio::spawn(async move {
                                run_sync(
                                    id.clone(),
                                    request,
                                    store,
                                    installed,
                                    cancel,
                                    out_tx,
                                    progress_sink,
                                    base_status,
                                )
                                .await;
                                cancels.lock().expect("sync cancels poisoned").remove(&id);
                                *syncing.lock().expect("syncing model poisoned") = None;
                            });
                        }
                    }
                    None => {
                        send_error(
                            out_tx,
                            &request_id,
                            bicycle_protocol::v1::ErrorCode::Protocol,
                            "this worker has no model store; sync is not available",
                            false,
                        )
                        .await;
                    }
                },
                Some(router_message::Body::DeleteModel(request)) => match &self.store {
                    Some(store) => {
                        let model_id = request.model_id;
                        // The store record may still say Present between
                        // spawning a sync and its first write: the in-memory
                        // marker is the authoritative one.
                        let syncing = self
                            .syncing
                            .lock()
                            .expect("syncing model poisoned")
                            .clone();
                        if !bicycle_protocol::manifest::is_valid_id(&model_id) {
                            send_error(
                                out_tx,
                                &request_id,
                                bicycle_protocol::v1::ErrorCode::Protocol,
                                "invalid model id",
                                false,
                            )
                            .await;
                        } else if self.runner.status().active_model.as_deref()
                            == Some(model_id.as_str())
                        {
                            send_error(
                                out_tx,
                                &request_id,
                                bicycle_protocol::v1::ErrorCode::ModelSwitching,
                                "unload the model before deleting it",
                                false,
                            )
                            .await;
                        } else if syncing.as_deref() == Some(model_id.as_str())
                            || store
                                .lock()
                                .expect("model store poisoned")
                                .get(&model_id)
                                .is_some_and(|record| {
                                    record.state
                                        == bicycle_protocol::state::DiskState::Syncing
                                })
                        {
                            send_error(
                                out_tx,
                                &request_id,
                                bicycle_protocol::v1::ErrorCode::SyncFailed,
                                "the model is still syncing",
                                true,
                            )
                            .await;
                        } else {
                            let root = store
                                .lock()
                                .expect("model store poisoned")
                                .root()
                                .to_path_buf();
                            let removed = tokio::fs::remove_dir_all(root.join(&model_id)).await;
                            if let Err(err) = removed
                                && err.kind() != std::io::ErrorKind::NotFound
                            {
                                send_error(
                                    out_tx,
                                    &request_id,
                                    bicycle_protocol::v1::ErrorCode::Internal,
                                    &format!("delete model files: {err}"),
                                    true,
                                )
                                .await;
                            } else {
                                {
                                    let mut store = store.lock().expect("model store poisoned");
                                    store.remove(&model_id);
                                    let _ = store.save();
                                }
                                self.installed
                                    .lock()
                                    .expect("installed models poisoned")
                                    .retain(|id| id != &model_id);
                                let _ = out_tx
                                    .send(WorkerMessage::session(worker_message::Body::Status(
                                        self.device_status(),
                                    )))
                                    .await;
                            }
                        }
                    }
                    None => {
                        send_error(
                            out_tx,
                            &request_id,
                            bicycle_protocol::v1::ErrorCode::Protocol,
                            "this worker has no model store; delete is not available",
                            false,
                        )
                        .await;
                    }
                },
                Some(router_message::Body::GetStatus(_)) => {
                    let _ = out_tx
                        .send(WorkerMessage::session(worker_message::Body::Status(
                            self.device_status(),
                        )))
                        .await;
                }
                Some(router_message::Body::RepoModels(models)) => {
                    self.repo_models.set(models);
                }
                // Liveness is covered by heartbeats; nothing to answer.
                Some(router_message::Body::Ping(_)) | Some(router_message::Body::HelloAck(_)) => {}
                // Forward compatibility: a newer router may send a request
                // this build does not know yet.
                #[allow(unreachable_patterns)]
                Some(_) => {
                    send_error(
                        out_tx,
                        &request_id,
                        bicycle_protocol::v1::ErrorCode::Protocol,
                        "unsupported request",
                        false,
                    )
                    .await;
                }
                // prost drops unknown oneof variants: a request id with no
                // body is a request from a newer router. Answer it instead of
                // letting the peer wait forever; session frames stay ignored.
                None => {
                    if !request_id.is_empty() {
                        send_error(
                            out_tx,
                            &request_id,
                            bicycle_protocol::v1::ErrorCode::Protocol,
                            "unsupported request",
                            false,
                        )
                        .await;
                    }
                }
            }
        }
    }

    /// The model the phone would run by default: the app's explicit choice
    /// first, then the last model it loaded (persisted in the model store).
    fn default_model(&self) -> String {
        if !self.config.default_model.is_empty() {
            return self.config.default_model.clone();
        }
        self.store
            .as_ref()
            .and_then(|store| {
                let store = store.lock().expect("model store poisoned");
                store.active_model().map(str::to_owned)
            })
            .unwrap_or_default()
    }

    /// Persist a load/switch target as the phone's default model, so the next
    /// `Hello` can report it even while nothing is loaded. The store also
    /// keeps it from being evicted by the LRU quota.
    fn remember_default_model(&self, model_id: &str) {
        let Some(store) = &self.store else { return };
        let mut store = store.lock().expect("model store poisoned");
        let installed = store
            .get(model_id)
            .is_some_and(|record| record.state.is_installed());
        if !installed || store.active_model() == Some(model_id) {
            return;
        }
        if store.set_active(Some(model_id)).is_ok() {
            let _ = store.save();
        }
    }

    /// Registration uplink: what this device can do and what it is.
    ///
    /// Sent in `Hello` on every (re)connect, so the router always sees the
    /// current model list and device identity without extra requests.
    fn capabilities(&self) -> Capabilities {
        let device = &self.config.device;
        Capabilities {
            installed_models: self
                .installed
                .lock()
                .expect("installed models poisoned")
                .clone(),
            ram_free_bytes: self.config.ram_free_bytes,
            disk_free_bytes: self.config.disk_free_bytes,
            backend: self.config.backend as i32,
            max_context: self.config.max_context,
            llama_cpp_build: self.config.llama_cpp_build.clone(),
            platform: device.platform.clone(),
            os_version: device.os_version.clone(),
            device_model: device.device_model.clone(),
            manufacturer: device.manufacturer.clone(),
            app_version: device.app_version.clone(),
            cpu_abi: device.cpu_abi.clone(),
            default_model: self.default_model(),
            supports_embeddings: self.runner.supports_embed(),
        }
    }

    fn device_status(&self) -> DeviceStatus {
        let runner = self.runner.status();
        let runtime_state = match runner.lifecycle {
            crate::lifecycle::Lifecycle::Unloaded => RuntimeState::Unloaded,
            crate::lifecycle::Lifecycle::Loading => RuntimeState::Loading,
            crate::lifecycle::Lifecycle::Ready => RuntimeState::Ready,
            crate::lifecycle::Lifecycle::Unloading => RuntimeState::Unloading,
            crate::lifecycle::Lifecycle::Failed => RuntimeState::Failed,
        };
        DeviceStatus {
            device_id: self.config.device_id.clone(),
            active_model: runner.active_model.unwrap_or_default(),
            installed_models: self
                .installed
                .lock()
                .expect("installed models poisoned")
                .clone(),
            battery_percent: self.config.battery_percent,
            temp_c: self.config.temp_c,
            disk_free_bytes: self.config.disk_free_bytes,
            ram_free_bytes: self.config.ram_free_bytes,
            backend: self.config.backend as i32,
            runtime_state: runtime_state as i32,
            ..DeviceStatus::default()
        }
    }
}

async fn send_dispatch_error(
    out_tx: &mpsc::Sender<WorkerMessage>,
    request_id: &str,
    err: &DispatchError,
) {
    send_error(
        out_tx,
        request_id,
        err.code(),
        &err.to_string(),
        err.retryable(),
    )
    .await;
}

async fn send_error(
    out_tx: &mpsc::Sender<WorkerMessage>,
    request_id: &str,
    code: bicycle_protocol::v1::ErrorCode,
    message: &str,
    retryable: bool,
) {
    let frame = WorkerMessage::event(
        request_id,
        1,
        worker_message::Body::Error(bicycle_protocol::v1::RequestError {
            code: code as i32,
            message: message.to_owned(),
            retryable,
        }),
    );
    let _ = out_tx.send(frame).await;
}

async fn heartbeat_loop(out_tx: mpsc::Sender<WorkerMessage>, device_id: String, period: Duration) {
    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let frame = WorkerMessage::session(worker_message::Body::Heartbeat(Heartbeat {
            device_id: device_id.clone(),
            sent_unix_ms: now_ms(),
        }));
        if out_tx.send(frame).await.is_err() {
            break;
        }
    }
}

/// Unique client nonce for the handshake. Random (not time based): the
/// router rejects a nonce it has seen in the last ten minutes, so a clock
/// jump backwards must not lock the phone out of reconnecting.
fn nonce() -> Vec<u8> {
    let mut nonce = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut nonce);
    nonce.to_vec()
}

/// Errors that reconnecting cannot fix: a bad endpoint, credentials or a
/// protocol mismatch. Retrying forever would hide the real problem from the
/// UI and hammer the router.
fn is_permanent(err: &SessionError) -> bool {
    match err {
        SessionError::Config(_) => true,
        SessionError::Status(status) => matches!(
            status.code(),
            tonic::Code::Unauthenticated
                | tonic::Code::PermissionDenied
                | tonic::Code::FailedPrecondition
                | tonic::Code::InvalidArgument
                | tonic::Code::Unimplemented
        ),
        SessionError::Handshake(_)
        | SessionError::Transport(_)
        | SessionError::Disconnected => false,
    }
}

/// Reconnect delay with ±20% jitter, so a fleet of phones does not retry in
/// lockstep after the router restarts.
fn jittered(delay: Duration) -> Duration {    use rand::Rng as _;
    let millis = delay.as_millis() as u64;
    if millis == 0 {
        return delay;
    }
    let percent = rand::rng().random_range(80..=120) as u64;
    Duration::from_millis((millis * percent / 100).max(1))
}

/// Split `http(s)://host:port` into host and port (443/80 when absent).
fn split_endpoint(endpoint: &str) -> Result<(String, u16), SessionError> {
    let (scheme, rest) = endpoint
        .split_once("://")
        .ok_or_else(|| SessionError::Config(format!("endpoint needs a scheme: {endpoint}")))?;
    let default_port = if scheme == "https" { 443 } else { 80 };
    let rest = rest.trim_end_matches('/');
    match rest.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => Ok((
            host.to_owned(),
            port.parse()
                .map_err(|_| SessionError::Config(format!("invalid port in {endpoint}")))?,
        )),
        _ => Ok((rest.to_owned(), default_port)),
    }
}

fn now_ms() -> u64 {
    bicycle_protocol::time::now_unix_ms().max(0) as u64
}

/// Map the wire load options to the engine config.
///
/// Zero/false values mean "no override": the worker keeps its own tuning
/// (the app's thread, KV and load-mode settings).
fn load_config(options: Option<bicycle_protocol::v1::LoadOptions>) -> LoadConfig {
    use bicycle_protocol::v1;

    let mut config = LoadConfig::no_overrides();
    let Some(options) = options else {
        return config;
    };
    config.n_ctx = options.n_ctx;
    config.n_threads = options.n_threads;
    config.n_gpu_layers = options.n_gpu_layers;
    config.kv_type = match v1::KvType::try_from(options.kv_type) {
        Ok(v1::KvType::F16) => KvType::F16,
        Ok(v1::KvType::Q80) => KvType::Q8_0,
        Ok(v1::KvType::Q40) => KvType::Q4_0,
        _ => KvType::Unspecified,
    };
    config.use_mmap = options.use_mmap;
    config.use_mlock = options.use_mlock;
    config
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issued_device_token_is_adopted_and_persisted() {        let dir = std::env::temp_dir().join(format!("bicycle-token-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut config = SessionConfig::new("http://127.0.0.1:1", "phone-1", "", "Pixel");
        config.device_token_file = Some(dir.join("nested/device_token"));
        config.pairing_secret = "spent-secret".into();

        let mut session = Session::new(config, Box::new(crate::engine::MockEngine::default()));
        session.adopt_issued_token("deadbeef");
        // A reconnect in the same process must use the issued token, not the
        // pairing secret that the router already rotated away.
        assert_eq!(session.config.device_token, "deadbeef");
        assert!(session.config.pairing_secret.is_empty());
        let saved = std::fs::read_to_string(dir.join("nested/device_token")).unwrap();
        assert_eq!(saved, "deadbeef");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn permanent_errors_stop_the_reconnect_loop() {
        assert!(is_permanent(&SessionError::Config("bad endpoint".into())));
        assert!(is_permanent(&SessionError::Status(
            tonic::Status::unauthenticated("invalid device token"),
        )));
        assert!(is_permanent(&SessionError::Status(
            tonic::Status::failed_precondition("protocol version mismatch"),
        )));
        // Transient failures keep retrying.
        assert!(!is_permanent(&SessionError::Status(
            tonic::Status::unavailable("router restarting"),
        )));
        assert!(!is_permanent(&SessionError::Disconnected));
    }

    fn store_with_model(name: &str, active: Option<&str>) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bicycle-default-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = ModelStore::open(dir.clone(), 1 << 30).unwrap();
        store.begin_sync("m1", 10, 1).unwrap();
        store.finish_sync("m1", 1).unwrap();
        if let Some(id) = active {
            store.set_active(Some(id)).unwrap();
        }
        store.save().unwrap();
        dir
    }

    #[test]
    fn capabilities_report_the_persisted_default_model() {
        let dir = store_with_model("report", Some("m1"));
        let mut config = SessionConfig::new("http://127.0.0.1:1", "phone-1", "", "Pixel");
        config.model_dir = dir.clone();
        let session = Session::new(config, Box::new(crate::engine::MockEngine::default()));
        assert_eq!(session.capabilities().default_model, "m1");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_app_default_model_wins_over_the_store() {
        let dir = store_with_model("precedence", Some("m1"));
        let mut config = SessionConfig::new("http://127.0.0.1:1", "phone-1", "", "Pixel");
        config.model_dir = dir.clone();
        config.default_model = "chosen-in-app".into();
        let session = Session::new(config, Box::new(crate::engine::MockEngine::default()));
        assert_eq!(session.capabilities().default_model, "chosen-in-app");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_load_target_becomes_the_default_model() {
        let dir = store_with_model("remember", None);
        let mut config = SessionConfig::new("http://127.0.0.1:1", "phone-1", "", "Pixel");
        config.model_dir = dir.clone();
        let session = Session::new(config, Box::new(crate::engine::MockEngine::default()));
        assert_eq!(session.capabilities().default_model, "");

        // Only models present on disk are remembered.
        session.remember_default_model("missing");
        assert_eq!(session.capabilities().default_model, "");
        session.remember_default_model("m1");
        assert_eq!(session.capabilities().default_model, "m1");
        // The choice survives a restart: it is persisted in state.json.
        let reopened = ModelStore::open(dir.clone(), 1 << 30).unwrap();
        assert_eq!(reopened.active_model(), Some("m1"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn link_status_tracks_failures_and_resets_on_connect() {
        let link = LinkStatus::default();
        assert_eq!(link.snapshot(), LinkSnapshot::default());

        link.failed("connect refused");
        link.failed("timeout");
        let snapshot = link.snapshot();
        assert!(!snapshot.online);
        assert_eq!(snapshot.failed_attempts, 2);
        assert_eq!(snapshot.last_error, "timeout");

        link.retry_scheduled(Duration::from_secs(5));
        assert!(link.snapshot().retry_at_unix_ms > 0);

        link.connected();
        let snapshot = link.snapshot();
        assert!(snapshot.online);
        assert_eq!(snapshot.failed_attempts, 0);
        assert!(snapshot.last_error.is_empty());
        assert_eq!(snapshot.retry_at_unix_ms, 0, "a retry deadline is cleared");

        link.disconnected();
        assert!(!link.is_online());
        assert_eq!(
            link.snapshot().failed_attempts,
            0,
            "a drop is not a failed attempt until the next connect fails"
        );
    }

    #[tokio::test]
    async fn a_failed_connect_is_reported_in_the_link_status() {
        // Port 1 on loopback refuses connections immediately.
        let config = SessionConfig::new("http://127.0.0.1:1", "phone-1", "token", "Pixel");
        let session = Session::new(config, Box::new(crate::engine::MockEngine::default()));
        let link = session.link_status();
        assert!(session.run().await.is_err());

        let snapshot = link.snapshot();
        assert!(!snapshot.online);
        assert_eq!(snapshot.failed_attempts, 1);
        assert!(!snapshot.last_error.is_empty(), "the reason is kept for the UI");
    }

    #[test]
    fn reconnect_jitter_stays_within_twenty_percent() {
        for _ in 0..100 {
            let delay = jittered(Duration::from_secs(10));
            assert!(delay >= Duration::from_secs(8), "{delay:?}");
            assert!(delay <= Duration::from_secs(12), "{delay:?}");
        }
        // Zero stays zero (no panic on the empty-duration edge).
        assert_eq!(jittered(Duration::ZERO), Duration::ZERO);
    }

    #[test]
    fn client_nonces_are_unique() {
        let a = nonce();
        let b = nonce();
        assert_eq!(a.len(), 16);
        assert_ne!(a, b);
    }

    #[test]
    fn capabilities_carry_device_profile_and_limits() {
        let mut config = SessionConfig::new("http://127.0.0.1:1", "phone-1", "", "Pixel 8");
        config.device = DeviceProfile {
            platform: "android".into(),
            os_version: "Android 14 (SDK 34)".into(),
            device_model: "Pixel 8".into(),
            manufacturer: "Google".into(),
            app_version: "0.1.0 (1)".into(),
            cpu_abi: "arm64-v8a".into(),
        };
        config.ram_free_bytes = 1 << 30;
        config.disk_free_bytes = 2 << 30;
        config.backend = Backend::Vulkan;
        config.max_context = 8192;
        config.llama_cpp_build = "b6000".into();
        config.installed_models = vec!["qwen".into()];

        let session = Session::new(config, Box::new(crate::engine::MockEngine::default()));
        let caps = session.capabilities();
        assert_eq!(caps.platform, "android");
        assert_eq!(caps.os_version, "Android 14 (SDK 34)");
        assert_eq!(caps.device_model, "Pixel 8");
        assert_eq!(caps.manufacturer, "Google");
        assert_eq!(caps.app_version, "0.1.0 (1)");
        assert_eq!(caps.cpu_abi, "arm64-v8a");
        assert_eq!(caps.ram_free_bytes, 1 << 30);
        assert_eq!(caps.disk_free_bytes, 2 << 30);
        assert_eq!(caps.backend, Backend::Vulkan as i32);
        assert_eq!(caps.max_context, 8192);
        assert_eq!(caps.llama_cpp_build, "b6000");
        assert_eq!(caps.installed_models, vec!["qwen".to_string()]);
    }
}
