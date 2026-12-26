//! PC-side model downloader: fills the repository from manifest sources.
//!
//! Behavior follows `docs/model-lifecycle.md`:
//!
//! - sources are tried by ascending `priority`, falling back on failure;
//! - interrupted transfers resume from `<file>.part` (HTTP Range, or a seek
//!   for local sources);
//! - the file is hashed while it is written and only renamed into place after
//!   the sha256 matches the manifest;
//! - at most [`MAX_CONCURRENT_DOWNLOADS`] downloads run at once, the rest wait
//!   in a queue;
//! - every state change is kept as a per-model snapshot and broadcast to
//!   subscribers (the desktop UI).
//!
//! Records survive restarts: `<repo>/downloads.json` keeps the last known
//! state of each model, and on startup partial `.part` files are reconciled
//! back into resumable records. Stale `.part` caches are dropped after
//! [`STALE_PART_AGE`].
//!
//! The repository remains the single source of truth: a completed download is
//! registered in [`ModelRepository`], and deleting a model only drops its
//! cached files - the repository JSON (`catalog.json` and each model's
//! `manifest.json`) is never rewritten, so the model stays listed and can be
//! downloaded again.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant, SystemTime},
};

use bicycle_protocol::manifest::{
    ManifestError, ModelManifest, ModelSource, SourceKind, is_valid_id,
};
use bicycle_protocol::time::now_unix;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::{Semaphore, broadcast},
};
use tokio_util::sync::CancellationToken;

use crate::control::models::repo::ModelRepository;

/// Concurrent transfers allowed by the router (architecture §6.4).
pub const MAX_CONCURRENT_DOWNLOADS: usize = 2;
/// Suffix of an incomplete model file.
pub const PART_SUFFIX: &str = ".part";
/// Marker written after a successful hash check.
pub const VERIFIED_MARKER: &str = ".verified";
/// Manifest file inside each model directory.
pub const MANIFEST_FILE: &str = "manifest.json";
/// Persistent download records, at the repository root.
pub const RECORDS_FILE: &str = "downloads.json";
/// Partial files older than this are dropped at startup (§6.6).
pub const STALE_PART_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
/// Schema version of [`RECORDS_FILE`].
const RECORDS_SCHEMA: u32 = 1;
/// Progress is written to disk at most this often.
const RECORD_PERSIST_INTERVAL: Duration = Duration::from_secs(1);

/// Progress events are coalesced to this interval per job.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
/// One source gets this long to answer a reachability probe.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
/// Overall window for pre-download source ranking probes; sources that do not
/// answer within this window keep their manifest order as fallbacks. Kept in
/// line with `PROBE_TIMEOUT` so a reachable-but-slower source is not dropped
/// just because the ranking window closed early.
const SOURCE_PROBE_WINDOW: Duration = Duration::from_secs(8);
/// Read/write buffer for model data.
const CHUNK_SIZE: usize = 64 * 1024;
/// A source that sends nothing for this long is abandoned.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Broadcast buffer for progress events; slow subscribers may lag (the
/// snapshot list always has the latest state).
const EVENT_CAPACITY: usize = 256;

// ============================================================================
// Public view
// ============================================================================

/// Lifecycle of one download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadState {
    /// Waiting for a concurrency slot.
    Queued,
    Downloading,
    /// Bytes are complete, sha256 is being compared.
    Verifying,
    Done,
    Failed,
    Cancelled,
}

impl DownloadState {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Downloading | Self::Verifying)
    }

    /// Stable name used in API and UI payloads.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Downloading => "downloading",
            Self::Verifying => "verifying",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Point-in-time state of one model download, as shown in the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadSnapshot {
    pub model_id: String,
    pub state: DownloadState,
    /// URL currently being fetched.
    pub source: Option<String>,
    pub received_bytes: u64,
    pub total_bytes: u64,
    pub error: Option<String>,
    pub updated_at_unix: u64,
}

impl DownloadSnapshot {
    fn new(model_id: &str, state: DownloadState, total_bytes: u64) -> Self {
        Self {
            model_id: model_id.to_owned(),
            state,
            source: None,
            received_bytes: 0,
            total_bytes,
            error: None,
            updated_at_unix: now_unix(),
        }
    }
}

/// Result of checking one download source from this machine's network.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceProbe {
    pub kind: SourceKind,
    pub url: String,
    pub priority: u32,
    /// The source answered and can serve the file on this network.
    pub reachable: bool,
    /// HTTP status, when the source answered at all.
    pub status: Option<u16>,
    /// Time until the response headers arrived.
    pub latency_ms: u64,
    /// Why the source is unreachable (or the HTTP error).
    pub error: Option<String>,
}

// ============================================================================
// DownloadManager
// ============================================================================

/// Shared download queue and progress feed.
#[derive(Debug, Clone)]
pub struct DownloadManager {
    inner: Arc<Inner>,
    /// Local directories searched before network sources.
    local_dirs: Arc<Vec<PathBuf>>,
}

#[derive(Debug)]
struct Inner {
    repo: Arc<ModelRepository>,
    max_bytes: u64,
    /// One permit per concurrent transfer.
    slots: Semaphore,
    jobs: StdMutex<BTreeMap<String, Job>>,
    events: broadcast::Sender<DownloadSnapshot>,
    client: reqwest::Client,
    /// Where the download records are persisted.
    records_path: PathBuf,
    /// Last progress write, to throttle disk traffic.
    last_persist: StdMutex<Instant>,
    /// Serializes record writes (two jobs may finish at the same time).
    persist_lock: StdMutex<()>,
}

#[derive(Debug)]
struct Job {
    snapshot: DownloadSnapshot,
    cancel: CancellationToken,
}

/// On-disk shape of [`RECORDS_FILE`].
#[derive(Debug, Serialize, Deserialize)]
struct RecordFile {
    schema_version: u32,
    records: Vec<DownloadSnapshot>,
}

impl DownloadManager {
    /// Create the manager for the repository at `repo`.
    ///
    /// `max_size_gb` is the soft quota from the router config. Records from a
    /// previous run are restored (unfinished transfers become resumable
    /// entries) and stale partial files are removed.
    pub fn new(repo: Arc<ModelRepository>, max_size_gb: u64) -> Result<Self, DownloadError> {
        // reqwest's rustls backend has no crypto provider of its own; the
        // workspace standard is ring (protocol::tls).
        bicycle_protocol::tls::install_crypto_provider();
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .user_agent(concat!("bicycle-router/", env!("CARGO_PKG_VERSION")))
            .build()?;

        cleanup_stale_parts(&repo, STALE_PART_AGE);
        let records_path = repo.root().join(RECORDS_FILE);
        let jobs = load_records(&repo, &records_path);
        tracing::info!(
            records = jobs.len(),
            path = %records_path.display(),
            "download records restored"
        );

        Ok(Self {
            inner: Arc::new(Inner {
                repo,
                max_bytes: max_size_gb.saturating_mul(1 << 30),
                slots: Semaphore::new(MAX_CONCURRENT_DOWNLOADS),
                jobs: StdMutex::new(jobs),
                events: broadcast::channel(EVENT_CAPACITY).0,
                client,
                records_path,
                last_persist: StdMutex::new(Instant::now() - RECORD_PERSIST_INTERVAL),
                persist_lock: StdMutex::new(()),
            }),
            local_dirs: Arc::new(Vec::new()),
        })
    }

    /// Search these local directories before network sources.
    pub fn with_local_dirs(mut self, local_dirs: Vec<PathBuf>) -> Self {
        self.local_dirs = Arc::new(local_dirs);
        self
    }

    /// Subscribe to progress events (one sender per UI stream).
    pub fn subscribe(&self) -> broadcast::Receiver<DownloadSnapshot> {
        self.inner.events.subscribe()
    }

    /// Check every source of `manifest` in parallel.
    ///
    /// HTTP(S) sources get a one-byte range request: a success status (or
    /// 416 for an empty range) means the address serves the file on this
    /// network. Local sources only need the file to exist. Results keep the
    /// manifest order (ascending priority).
    pub async fn probe_sources(&self, manifest: &ModelManifest) -> Vec<SourceProbe> {
        let mut tasks = tokio::task::JoinSet::new();
        for source in &manifest.sources {
            let client = self.inner.client.clone();
            let source = source.clone();
            tasks.spawn(async move { probe_source(client, source).await });
        }
        let mut probes = Vec::new();
        while let Some(joined) = tasks.join_next().await {
            if let Ok(probe) = joined {
                probes.push(probe);
            }
        }
        probes.sort_by_key(|probe| probe.priority);
        for probe in &probes {
            tracing::info!(
                model = %manifest.id,
                url = %probe.url,
                reachable = probe.reachable,
                status = ?probe.status,
                latency_ms = probe.latency_ms,
                error = probe.error.as_deref().unwrap_or(""),
                "download source probed"
            );
        }
        probes
    }

    /// Current snapshot of one model, if it was ever downloaded.
    pub fn get(&self, model_id: &str) -> Option<DownloadSnapshot> {
        self.inner
            .jobs
            .lock()
            .expect("download jobs poisoned")
            .get(model_id)
            .map(|j| j.snapshot.clone())
    }

    /// Snapshots of every known job, ordered by model id.
    pub fn list(&self) -> Vec<DownloadSnapshot> {
        self.inner
            .jobs
            .lock()
            .expect("download jobs poisoned")
            .values()
            .map(|j| j.snapshot.clone())
            .collect()
    }

    /// Whether a transfer for this model is queued or running.
    pub fn is_active(&self, model_id: &str) -> bool {
        self.inner
            .jobs
            .lock()
            .expect("download jobs poisoned")
            .get(model_id)
            .is_some_and(|j| j.snapshot.state.is_active())
    }

    /// Bytes currently used by the repository (manifests, models, `.part`).
    pub fn usage_bytes(&self) -> u64 {
        dir_size(
            &self
                .inner
                .repo
                .root()
                .join(crate::control::models::repo::MODELS_DIR),
        )
    }

    /// Soft quota, in bytes.
    pub fn max_bytes(&self) -> u64 {
        self.inner.max_bytes
    }

    /// Queue a download and return immediately with its initial snapshot.
    ///
    /// The manifest is registered in the repository right away so the model
    /// is visible to the UI while it downloads; a job that already runs for
    /// the same model is rejected.
    pub fn start(&self, manifest: ModelManifest) -> Result<DownloadSnapshot, DownloadError> {
        self.start_with_source(manifest, None)
    }

    /// Like [`start`](Self::start), but try `source` before any other address.
    ///
    /// `source` must be one of the manifest's source URLs; the remaining
    /// sources stay as fallbacks. The stored manifest is not rewritten, so
    /// the configured priority order survives the download.
    pub fn start_with_source(
        &self,
        manifest: ModelManifest,
        source: Option<&str>,
    ) -> Result<DownloadSnapshot, DownloadError> {
        manifest
            .validate()
            .map_err(|source| DownloadError::InvalidManifest {
                id: manifest.id.clone(),
                source,
            })?;
        if let Some(url) = source
            && !manifest
                .sources
                .iter()
                .any(|candidate| candidate.url == url)
        {
            return Err(DownloadError::UnknownSource(url.to_owned()));
        }
        tracing::info!(
            model = %manifest.id,
            source = source.unwrap_or("(manifest order)"),
            "creating model download task"
        );
        // Only a complete file of the expected size counts as present; a
        // leftover wrong-sized file must be replaced, not reported as Done.
        if self.inner.repo.is_downloaded(&manifest) {
            return Err(DownloadError::AlreadyPresent(manifest.id));
        }

        // The repository walk is slow: measure usage before taking the jobs
        // lock so the UI's polls are not blocked behind a disk scan.
        let free = self.inner.max_bytes.saturating_sub(self.usage_bytes());

        let mut jobs = self.inner.jobs.lock().expect("download jobs poisoned");
        if jobs
            .get(&manifest.id)
            .is_some_and(|job| job.snapshot.state.is_active())
        {
            return Err(DownloadError::AlreadyActive(manifest.id));
        }
        if manifest.size_bytes > free {
            return Err(DownloadError::Quota {
                needed: manifest.size_bytes,
                free,
            });
        }

        let mut snapshot =
            DownloadSnapshot::new(&manifest.id, DownloadState::Queued, manifest.size_bytes);
        // Show the chosen address right away; the job overwrites it with the
        // source it actually tries.
        if let Some(url) = source {
            snapshot.source = Some(url.to_owned());
        }
        let cancel = CancellationToken::new();
        jobs.insert(
            manifest.id.clone(),
            Job {
                snapshot: snapshot.clone(),
                cancel: cancel.clone(),
            },
        );
        drop(jobs);

        self.inner.repo.upsert(manifest.clone());
        self.inner.emit(snapshot.clone());
        self.inner.persist(true);

        let manager = self.clone();
        let preferred = source.map(str::to_owned);
        tokio::spawn(async move { manager.run(manifest, cancel, preferred).await });
        Ok(snapshot)
    }

    /// Ask a queued/running download to stop. The `.part` file is kept for a
    /// later resume. Returns the current snapshot, or `None` when nothing is
    /// active for this model.
    pub fn cancel(&self, model_id: &str) -> Option<DownloadSnapshot> {
        let jobs = self.inner.jobs.lock().expect("download jobs poisoned");
        let job = jobs.get(model_id)?;
        if !job.snapshot.state.is_active() {
            return None;
        }
        job.cancel.cancel();
        Some(job.snapshot.clone())
    }

    /// Drop finished records (done, failed, cancelled) from the list and from
    /// disk. Model files and `.part` caches are kept, so a later download
    /// still resumes. Returns how many records were removed.
    pub fn clear_finished(&self) -> usize {
        let removed = {
            let mut jobs = self.inner.jobs.lock().expect("download jobs poisoned");
            let before = jobs.len();
            jobs.retain(|_, job| job.snapshot.state.is_active());
            before - jobs.len()
        };
        if removed > 0 {
            self.inner.persist(true);
        }
        removed
    }

    /// Delete a model's local cache from the repository.
    ///
    /// Only downloaded data is removed: the model file, partial transfers and
    /// the verified marker. Repository JSON is never touched - `catalog.json`
    /// keeps the entry and the model's `manifest.json` stays on disk - so the
    /// model remains listed and can be downloaded again. `referenced_by`
    /// lists models installed on connected workers; those may not be deleted.
    /// An active download also blocks deletion.
    pub async fn delete(
        &self,
        model_id: &str,
        referenced_by: &[String],
    ) -> Result<(), DownloadError> {
        if self.is_active(model_id) {
            return Err(DownloadError::Busy(model_id.to_owned()));
        }
        if referenced_by.iter().any(|id| id == model_id) {
            return Err(DownloadError::InUse(model_id.to_owned()));
        }
        // The id names a directory; never let it escape the repository.
        if !is_valid_id(model_id) {
            return Err(DownloadError::InvalidManifest {
                id: model_id.to_owned(),
                source: ManifestError::InvalidId(model_id.to_owned()),
            });
        }

        let dir = self.model_dir(model_id);
        let manifest = self.inner.repo.get(model_id).or_else(|| {
            std::fs::read_to_string(dir.join(MANIFEST_FILE))
                .ok()
                .and_then(|json| ModelManifest::from_json(&json).ok())
        });
        let model_file = manifest.as_ref().map(|manifest| manifest.file.clone());

        match fs::read_dir(&dir).await {
            Ok(mut entries) => {
                while let Some(entry) = entries.next_entry().await? {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let is_cache = name == VERIFIED_MARKER
                        || name.ends_with(PART_SUFFIX)
                        || model_file.as_deref() == Some(name.as_str());
                    if !is_cache {
                        continue;
                    }
                    match fs::remove_file(entry.path()).await {
                        Ok(()) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(err) => return Err(err.into()),
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        self.inner
            .jobs
            .lock()
            .expect("download jobs poisoned")
            .remove(model_id);
        self.inner.persist(true);
        Ok(())
    }

    fn model_dir(&self, model_id: &str) -> PathBuf {
        self.inner
            .repo
            .root()
            .join(crate::control::models::repo::MODELS_DIR)
            .join(model_id)
    }

    // ------------------------------------------------------------------
    // Job task
    // ------------------------------------------------------------------

    async fn run(
        &self,
        manifest: ModelManifest,
        cancel: CancellationToken,
        preferred: Option<String>,
    ) {
        let permit = tokio::select! {
            _ = cancel.cancelled() => {
                self.inner.finish(&manifest.id, DownloadState::Cancelled, None);
                return;
            }
            permit = self.inner.slots.acquire() => permit,
        };
        // The semaphore is never closed, so acquisition cannot fail.
        let _permit = permit.expect("download semaphore closed");

        let result = self
            .inner
            .download(&manifest, &cancel, &self.local_dirs, preferred.as_deref())
            .await;
        match result {
            Ok(()) => self.inner.finish(&manifest.id, DownloadState::Done, None),
            Err(JobError::Cancelled) => {
                self.inner
                    .finish(&manifest.id, DownloadState::Cancelled, None)
            }
            Err(JobError::Failed(message)) => {
                self.inner
                    .finish(&manifest.id, DownloadState::Failed, Some(message))
            }
        }
    }
}

impl Inner {
    fn emit(&self, snapshot: DownloadSnapshot) {
        // No subscriber is not an error.
        let _ = self.events.send(snapshot);
    }

    /// Update a job in place and broadcast the new snapshot.
    fn mutate(&self, model_id: &str, f: impl FnOnce(&mut DownloadSnapshot)) {
        let snapshot = {
            let mut jobs = self.jobs.lock().expect("download jobs poisoned");
            let Some(job) = jobs.get_mut(model_id) else {
                return;
            };
            f(&mut job.snapshot);
            job.snapshot.updated_at_unix = now_unix();
            job.snapshot.clone()
        };
        self.emit(snapshot);
        self.persist(false);
    }

    fn finish(&self, model_id: &str, state: DownloadState, error: Option<String>) {
        self.mutate(model_id, |snapshot| {
            snapshot.state = state;
            snapshot.error = error;
            if state == DownloadState::Done {
                snapshot.received_bytes = snapshot.total_bytes;
            }
        });
        // State transitions always make it to disk, progress is throttled.
        self.persist(true);
    }

    /// Write the current records to disk (throttled unless `force`).
    fn persist(&self, force: bool) {
        {
            let mut last = self.last_persist.lock().expect("download records poisoned");
            if !force && last.elapsed() < RECORD_PERSIST_INTERVAL {
                return;
            }
            *last = Instant::now();
        }

        let records: Vec<DownloadSnapshot> = self
            .jobs
            .lock()
            .expect("download jobs poisoned")
            .values()
            .map(|job| job.snapshot.clone())
            .collect();
        let file = RecordFile {
            schema_version: RECORDS_SCHEMA,
            records,
        };
        let json = match serde_json::to_string_pretty(&file) {
            Ok(json) => json,
            Err(err) => {
                tracing::warn!(%err, "cannot serialize download records");
                return;
            }
        };
        // Two finishing jobs can race; serialize the whole write so one
        // cannot rename the other's temp file away.
        let _serialized = self.persist_lock.lock().expect("download records poisoned");
        let tmp = self.records_path.with_extension("json.tmp");
        let written = std::fs::write(&tmp, json).and_then(|()| {
            // Windows rename does not replace an existing file; POSIX rename
            // is atomic, so a crash never loses the previous records.
            #[cfg(windows)]
            if self.records_path.exists() {
                std::fs::remove_file(&self.records_path)?;
            }
            std::fs::rename(&tmp, &self.records_path)
        });
        if let Err(err) = written {
            tracing::warn!(%err, path = %self.records_path.display(), "cannot persist download records");
        }
    }

    fn progress(&self, model_id: &str, received: u64) {
        self.mutate(model_id, |snapshot| snapshot.received_bytes = received);
    }

    /// Fetch one model into `<repo>/models/<id>/<file>`, trying every source.
    async fn download(
        &self,
        manifest: &ModelManifest,
        cancel: &CancellationToken,
        local_dirs: &[PathBuf],
        preferred: Option<&str>,
    ) -> Result<(), JobError> {
        let dir = self
            .repo
            .root()
            .join(crate::control::models::repo::MODELS_DIR)
            .join(&manifest.id);
        fs::create_dir_all(&dir).await?;
        // Persist the manifest so a restart rescans this model as a catalog
        // entry, even while the GGUF file is missing or incomplete.
        fs::write(
            dir.join(MANIFEST_FILE),
            serde_json::to_string_pretty(manifest)?,
        )
        .await?;

        let final_path = dir.join(&manifest.file);
        let part_path = dir.join(format!("{}{PART_SUFFIX}", manifest.file));
        // A final-named file of the wrong size is stale/corrupt data and must
        // never survive a successful rename nor satisfy `is_downloaded`.
        if tokio::fs::metadata(&final_path)
            .await
            .is_ok_and(|meta| meta.len() != manifest.size_bytes)
        {
            let _ = fs::remove_file(&final_path).await;
        }

        let mut sources = manifest.sources.clone();
        // A model already present in a configured local directory is copied
        // instead of downloaded, whatever the manifest's source order says.
        for dir in local_dirs {
            let path = dir.join(&manifest.id).join(&manifest.file);
            if path.is_file() {
                sources.push(ModelSource {
                    kind: SourceKind::Local,
                    url: format!("file://{}", path.display()),
                    priority: 0,
                });
            }
        }
        // Local files first (no network), then the chosen address, then the
        // manifest's priority order.
        let preferred = preferred.filter(|url| sources.iter().any(|source| source.url == *url));
        sources.sort_by_key(|source| {
            let is_preferred = preferred.is_some_and(|url| source.url == url);
            (
                source.kind != SourceKind::Local && !is_preferred,
                source.priority,
            )
        });
        if preferred.is_none() {
            let has_network = sources.iter().any(|source| source.kind != SourceKind::Local);
            if has_network {
                self.mutate(&manifest.id, |snapshot| {
                    snapshot.state = DownloadState::Downloading;
                    snapshot.source = Some("正在探测下载源…".to_owned());
                    snapshot.error = None;
                });
            }
            sources = self.rank_network_sources(&manifest.id, sources).await;
        }

        let mut last_error = format!("model {} has no usable source", manifest.id);
        for source in &sources {
            if cancel.is_cancelled() {
                return Err(JobError::Cancelled);
            }
            self.mutate(&manifest.id, |snapshot| {
                snapshot.state = DownloadState::Downloading;
                snapshot.source = Some(source.url.clone());
                snapshot.error = None;
            });
            tracing::info!(
                model = %manifest.id,
                kind = ?source.kind,
                url = %source.url,
                "trying model source"
            );

            match self.fetch(manifest, source, &part_path, cancel).await {
                Ok((hasher, total)) => {
                    if total != manifest.size_bytes {
                        last_error = format!(
                            "{}: size mismatch (got {total} bytes, manifest says {})",
                            source.url, manifest.size_bytes
                        );
                        tracing::warn!(
                            model = %manifest.id, url = %source.url, error = %last_error,
                            "download source failed"
                        );
                        // A short file can be completed by the next source; an
                        // oversized one cannot.
                        if total > manifest.size_bytes {
                            let _ = fs::remove_file(&part_path).await;
                        }
                        continue;
                    }

                    self.mutate(&manifest.id, |snapshot| {
                        snapshot.state = DownloadState::Verifying;
                        snapshot.received_bytes = total;
                    });
                    let digest = hex::encode(hasher.finalize());
                    if digest == manifest.sha256 {
                        fs::rename(&part_path, &final_path).await?;
                        fs::write(dir.join(VERIFIED_MARKER), &digest).await?;
                        tracing::info!(
                            model = %manifest.id, url = %source.url,
                            "model downloaded and verified"
                        );
                        return Ok(());
                    }

                    last_error = format!(
                        "{}: sha256 mismatch (got {digest}, manifest says {})",
                        source.url, manifest.sha256
                    );
                    tracing::warn!(
                        model = %manifest.id, url = %source.url, error = %last_error,
                        "download source failed"
                    );
                    // Corrupt data: never resume from it.
                    let _ = fs::remove_file(&part_path).await;
                }
                Err(FetchError::Cancelled) => return Err(JobError::Cancelled),
                Err(FetchError::Failed(message)) => {
                    tracing::warn!(
                        model = %manifest.id, url = %source.url, error = %message,
                        "download source failed"
                    );
                    last_error = message;
                }
            }
        }
        Err(JobError::Failed(last_error))
    }

    /// Order network sources by measured reachability and header latency.
    ///
    /// Manifest priority alone picks an unreachable `huggingface.co` or a slow
    /// mirror first and wastes 10–30s on timeouts per download. Probing for a
    /// short bounded window lets a reachable fast mirror win while unresponsive
    /// sources stay as fallbacks in priority order. Local sources stay first.
    async fn rank_network_sources(
        &self,
        model_id: &str,
        sources: Vec<ModelSource>,
    ) -> Vec<ModelSource> {
        let local: Vec<ModelSource> = sources
            .iter()
            .filter(|source| source.kind == SourceKind::Local)
            .cloned()
            .collect();
        let network: Vec<ModelSource> = sources
            .into_iter()
            .filter(|source| source.kind != SourceKind::Local)
            .collect();
        if network.len() <= 1 {
            let mut all = local;
            all.extend(network);
            return all;
        }

        let mut tasks = tokio::task::JoinSet::new();
        for source in &network {
            let client = self.client.clone();
            let source = source.clone();
            tasks.spawn(async move { probe_source(client, source).await });
        }
        let mut latencies: Vec<(u64, u32, String)> = Vec::new();
        let deadline = tokio::time::Instant::now() + SOURCE_PROBE_WINDOW;
        let mut min_deadline = deadline;
        loop {
            let now = tokio::time::Instant::now();
            let until = min_deadline.min(deadline);
            if until <= now || tasks.is_empty() {
                break;
            }
            match tokio::time::timeout(until.saturating_duration_since(now), tasks.join_next()).await {
                Ok(Some(joined)) => {
                    if let Ok(probe) = joined
                        && probe.reachable
                        && !latencies.iter().any(|(_, _, url)| url == &probe.url)
                    {
                        latencies.push((probe.latency_ms, probe.priority, probe.url));
                        // A reachable source exists: wait a short grace for a
                        // faster alternative, but don't burn the whole window.
                        let grace = tokio::time::Instant::now() + Duration::from_secs(2);
                        if grace < min_deadline {
                            min_deadline = grace;
                        }
                    }
                }
                Ok(None) => break,
                Err(_) => break,
            }
        }
        tasks.abort_all();
        latencies.sort_by_key(|(latency, priority, _)| (*latency, *priority));

        let mut ordered: Vec<ModelSource> = local;
        let mut added = std::collections::BTreeSet::new();
        for (_, _, url) in &latencies {
            if let Some(source) = network.iter().find(|source| &source.url == url)
                && added.insert(source.url.clone())
            {
                ordered.push(source.clone());
            }
        }
        for source in &network {
            if !added.contains(&source.url) {
                ordered.push(source.clone());
            }
        }
        tracing::info!(
            model = %model_id,
            reachable = latencies.len(),
            order = ?ordered.iter().map(|source| source.url.as_str()).collect::<Vec<_>>(),
            "ranked download sources by probe"
        );
        ordered
    }

    /// Copy one source into the `.part` file, resuming where possible.
    ///
    /// On success returns the hash of the whole part file and its length.
    async fn fetch(
        &self,
        manifest: &ModelManifest,
        source: &ModelSource,
        part_path: &Path,
        cancel: &CancellationToken,
    ) -> Result<(Sha256, u64), FetchError> {
        match source.kind {
            SourceKind::Local => {
                self.copy_local(source, part_path, manifest.size_bytes, cancel)
                    .await
            }
            SourceKind::Lan | SourceKind::Hf => {
                self.fetch_http(source, part_path, manifest.size_bytes, cancel)
                    .await
            }
        }
    }

    async fn copy_local(
        &self,
        source: &ModelSource,
        part_path: &Path,
        expected: u64,
        cancel: &CancellationToken,
    ) -> Result<(Sha256, u64), FetchError> {
        let path = local_path(&source.url).ok_or_else(|| {
            FetchError::Failed(format!("local source is not a file path: {}", source.url))
        })?;
        let mut src = fs::File::open(&path)
            .await
            .map_err(|err| FetchError::Failed(format!("open {}: {err}", path.display())))?;

        let (mut hasher, offset) = hash_part(part_path, cancel).await?;
        if offset > 0 {
            src.seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(|err| FetchError::Failed(format!("seek {}: {err}", path.display())))?;
        }
        let mut dst = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(part_path)
            .await
            .map_err(|err| FetchError::Failed(format!("open {}: {err}", part_path.display())))?;

        let mut received = offset;
        let mut buffer = vec![0u8; CHUNK_SIZE];
        let mut last_emit = Instant::now();
        self.progress(&source_model_id(part_path), received);
        loop {
            if cancel.is_cancelled() {
                return Err(FetchError::Cancelled);
            }
            let n = src
                .read(&mut buffer)
                .await
                .map_err(|err| FetchError::Failed(format!("read {}: {err}", path.display())))?;
            if n == 0 {
                break;
            }
            dst.write_all(&buffer[..n]).await.map_err(|err| {
                FetchError::Failed(format!("write {}: {err}", part_path.display()))
            })?;
            hasher.update(&buffer[..n]);
            received += n as u64;
            if received > expected {
                let _ = fs::remove_file(part_path).await;
                return Err(FetchError::Failed(format!(
                    "{}: source is larger than the manifest ({expected} bytes)",
                    source.url
                )));
            }
            if last_emit.elapsed() >= PROGRESS_INTERVAL {
                self.progress(&source_model_id(part_path), received);
                last_emit = Instant::now();
            }
        }
        dst.flush()
            .await
            .map_err(|err| FetchError::Failed(format!("flush {}: {err}", part_path.display())))?;
        self.progress(&source_model_id(part_path), received);
        Ok((hasher, received))
    }

    async fn fetch_http(
        &self,
        source: &ModelSource,
        part_path: &Path,
        expected: u64,
        cancel: &CancellationToken,
    ) -> Result<(Sha256, u64), FetchError> {
        let (mut hasher, mut offset) = hash_part(part_path, cancel).await?;

        let mut request = self.client.get(&source.url);
        if offset > 0 {
            request = request.header(reqwest::header::RANGE, format!("bytes={offset}-"));
        }

        let response = tokio::select! {
            _ = cancel.cancelled() => return Err(FetchError::Cancelled),
            result = tokio::time::timeout(STALL_TIMEOUT, request.send()) => match result {
                Err(_) => return Err(FetchError::Failed(format!("{}: connect timed out", source.url))),
                Ok(Err(err)) => return Err(FetchError::Failed(format!("{}: {err}", source.url))),
                Ok(Ok(response)) => response,
            },
        };

        let status = response.status();
        if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && offset > 0 {
            // The partial file already covers the remote file; let the
            // caller verify it.
            return Ok((hasher, offset));
        }
        if !status.is_success() {
            return Err(FetchError::Failed(format!("{}: HTTP {status}", source.url)));
        }

        // A server that ignores Range starts over: drop the partial data.
        let resumed = offset > 0 && status == reqwest::StatusCode::PARTIAL_CONTENT;
        if offset > 0 && !resumed {
            let _ = fs::remove_file(part_path).await;
            hasher = Sha256::new();
            offset = 0;
        }

        let mut dst = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(part_path)
            .await
            .map_err(|err| FetchError::Failed(format!("open {}: {err}", part_path.display())))?;

        let mut received = offset;
        let mut response = response;
        let mut last_emit = Instant::now();
        self.progress(&source_model_id(part_path), received);
        loop {
            let chunk = tokio::select! {
                _ = cancel.cancelled() => return Err(FetchError::Cancelled),
                result = tokio::time::timeout(STALL_TIMEOUT, response.chunk()) => match result {
                    Err(_) => return Err(FetchError::Failed(format!("{}: stalled", source.url))),
                    Ok(Err(err)) => return Err(FetchError::Failed(format!("{}: {err}", source.url))),
                    Ok(Ok(None)) => break,
                    Ok(Ok(Some(chunk))) => chunk,
                },
            };
            dst.write_all(&chunk).await.map_err(|err| {
                FetchError::Failed(format!("write {}: {err}", part_path.display()))
            })?;
            hasher.update(&chunk);
            received += chunk.len() as u64;
            if received > expected {
                let _ = fs::remove_file(part_path).await;
                return Err(FetchError::Failed(format!(
                    "{}: source is larger than the manifest ({expected} bytes)",
                    source.url
                )));
            }
            if last_emit.elapsed() >= PROGRESS_INTERVAL {
                self.progress(&source_model_id(part_path), received);
                last_emit = Instant::now();
            }
        }
        dst.flush()
            .await
            .map_err(|err| FetchError::Failed(format!("flush {}: {err}", part_path.display())))?;
        self.progress(&source_model_id(part_path), received);
        Ok((hasher, received))
    }
}

// ============================================================================
// Helpers
// ============================================================================

/// Model id encoded in `<dir>/<file>.part`'s parent directory name.
fn source_model_id(part_path: &Path) -> String {
    part_path
        .parent()
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Hash an existing partial file, returning an empty hash for a missing one.
///
/// Checks `cancel` between chunks: hashing a multi-GB resume can take minutes.
async fn hash_part(path: &Path, cancel: &CancellationToken) -> Result<(Sha256, u64), FetchError> {
    let mut hasher = Sha256::new();
    let mut file = match fs::File::open(path).await {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok((hasher, 0)),
        Err(err) => {
            return Err(FetchError::Failed(format!(
                "read {}: {err}",
                path.display()
            )));
        }
    };
    let mut buffer = vec![0u8; CHUNK_SIZE];
    let mut total = 0u64;
    loop {
        if cancel.is_cancelled() {
            return Err(FetchError::Cancelled);
        }
        let n = file
            .read(&mut buffer)
            .await
            .map_err(|err| FetchError::Failed(format!("read {}: {err}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
        total += n as u64;
    }
    Ok((hasher, total))
}

/// Restore records from a previous run.
///
/// Active states become resumable failures, completed models are marked done,
/// and records without a file on disk are dropped. Orphan `.part` files (no
/// record, e.g. an older version or a deleted records file) are added back so
/// their bytes are not invisible.
fn load_records(repo: &ModelRepository, path: &Path) -> BTreeMap<String, Job> {
    let mut jobs = BTreeMap::new();

    let records = match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<RecordFile>(&text) {
            Ok(file) => file.records,
            Err(err) => {
                tracing::warn!(%err, path = %path.display(), "invalid download records; starting empty");
                Vec::new()
            }
        },
        Err(_) => Vec::new(),
    };

    for mut snapshot in records {
        let Some(manifest) = repo.get(&snapshot.model_id) else {
            continue;
        };
        let dir = repo
            .root()
            .join(crate::control::models::repo::MODELS_DIR)
            .join(&manifest.id);
        let final_path = dir.join(&manifest.file);
        let part_path = dir.join(format!("{}{PART_SUFFIX}", manifest.file));

        snapshot.source = None;
        snapshot.total_bytes = manifest.size_bytes;
        let complete_on_disk =
            std::fs::metadata(&final_path).is_ok_and(|meta| meta.len() == manifest.size_bytes);
        if complete_on_disk {
            snapshot.state = DownloadState::Done;
            snapshot.error = None;
            snapshot.received_bytes = manifest.size_bytes;
        } else if let Ok(meta) = std::fs::metadata(&part_path) {
            snapshot.state = DownloadState::Failed;
            snapshot.error = Some(format!(
                "上次下载中断，已缓存 {} 字节，可继续下载",
                meta.len()
            ));
            snapshot.received_bytes = meta.len();
        } else {
            continue;
        }
        jobs.insert(
            snapshot.model_id.clone(),
            Job {
                snapshot,
                cancel: CancellationToken::new(),
            },
        );
    }

    // Orphan partial files are still resumable.
    if let Ok(entries) =
        std::fs::read_dir(repo.root().join(crate::control::models::repo::MODELS_DIR))
    {
        for entry in entries.flatten() {
            let dir = entry.path();
            let Some(id) = dir.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !dir.is_dir() || jobs.contains_key(id) {
                continue;
            }
            let Some(manifest) = repo.get(id) else {
                continue;
            };
            let part_path = dir.join(format!("{}{PART_SUFFIX}", manifest.file));
            let Ok(meta) = std::fs::metadata(&part_path) else {
                continue;
            };
            if meta.len() == 0 {
                continue;
            }
            jobs.insert(
                id.to_owned(),
                Job {
                    snapshot: DownloadSnapshot {
                        model_id: id.to_owned(),
                        state: DownloadState::Failed,
                        source: None,
                        received_bytes: meta.len(),
                        total_bytes: manifest.size_bytes,
                        error: Some("发现未完成的下载缓存，可继续下载".to_owned()),
                        updated_at_unix: now_unix(),
                    },
                    cancel: CancellationToken::new(),
                },
            );
        }
    }

    jobs
}

/// Remove `.part` caches older than `max_age` (architecture §6.6).
fn cleanup_stale_parts(repo: &ModelRepository, max_age: Duration) {
    let Ok(entries) = std::fs::read_dir(repo.root().join(crate::control::models::repo::MODELS_DIR))
    else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.path().is_dir() {
            continue;
        }
        let Ok(files) = std::fs::read_dir(entry.path()) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            let is_part = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(PART_SUFFIX));
            if !is_part {
                continue;
            }
            let stale = file
                .metadata()
                .and_then(|meta| meta.modified())
                .map(|modified| {
                    SystemTime::now()
                        .duration_since(modified)
                        .map(|age| age > max_age)
                        .unwrap_or(false)
                })
                .unwrap_or(false);
            if !stale {
                continue;
            }
            match std::fs::remove_file(&path) {
                Ok(()) => tracing::info!(path = %path.display(), "removed stale partial download"),
                Err(err) => {
                    tracing::warn!(%err, path = %path.display(), "cannot remove stale partial download")
                }
            }
        }
    }
}

/// Resolve a `Local` source URL to a filesystem path.
///
/// Accepts a plain path and `file://` URLs (`file:///D:/models/x.gguf` on
/// Windows). Percent-encoding is not decoded; keep local paths plain.
pub fn local_path(url: &str) -> Option<PathBuf> {
    let Some(rest) = url.strip_prefix("file://") else {
        if url.contains("://") {
            return None;
        }
        return Some(PathBuf::from(url));
    };
    // On Windows a drive path arrives as `/D:/...`; strip the leading slash.
    let drive =
        cfg!(windows) && rest.len() > 2 && rest.as_bytes()[0] == b'/' && rest.as_bytes()[2] == b':';
    Some(PathBuf::from(if drive { &rest[1..] } else { rest }))
}

/// Check one source without transferring the model.
///
/// HTTP(S) sources are asked for a single byte: the response headers prove
/// the address works, and dropping the body closes the connection.
async fn probe_source(client: reqwest::Client, source: ModelSource) -> SourceProbe {
    let started = Instant::now();
    let mut probe = SourceProbe {
        kind: source.kind,
        url: source.url.clone(),
        priority: source.priority,
        reachable: false,
        status: None,
        latency_ms: 0,
        error: None,
    };

    match source.kind {
        SourceKind::Local => match local_path(&source.url) {
            Some(path) if path.is_file() => probe.reachable = true,
            Some(path) => probe.error = Some(format!("找不到文件：{}", path.display())),
            None => probe.error = Some("不是本地文件路径".to_owned()),
        },
        SourceKind::Lan | SourceKind::Hf => {
            let request = client
                .get(&source.url)
                .header(reqwest::header::RANGE, "bytes=0-0");
            match tokio::time::timeout(PROBE_TIMEOUT, request.send()).await {
                Err(_) => probe.error = Some("连接超时".to_owned()),
                Ok(Err(err)) => probe.error = Some(err.to_string()),
                Ok(Ok(response)) => {
                    let status = response.status();
                    probe.status = Some(status.as_u16());
                    // 416 means the resource exists but the range is empty.
                    probe.reachable =
                        status.is_success() || status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE;
                    if !probe.reachable {
                        probe.error = Some(format!("HTTP {status}"));
                    }
                }
            }
        }
    }

    probe.latency_ms = started.elapsed().as_millis() as u64;
    probe
}

/// Total size of a directory tree (metadata only).
fn dir_size(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() {
            total += dir_size(&entry.path());
        } else {
            total += meta.len();
        }
    }
    total
}

// ============================================================================
// Errors
// ============================================================================

#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    #[error("model {0:?} is already downloading")]
    AlreadyActive(String),
    #[error("model {0:?} is already present; delete it first to download again")]
    AlreadyPresent(String),
    #[error("model {0:?} has an active download or is in use")]
    Busy(String),
    #[error("model {0:?} is installed on a connected worker")]
    InUse(String),
    #[error("download source {0:?} is not listed in the model manifest")]
    UnknownSource(String),
    #[error("repository quota exceeded: {needed} bytes needed, {free} bytes free")]
    Quota { needed: u64, free: u64 },
    #[error("invalid manifest for {id:?}: {source}")]
    InvalidManifest {
        id: String,
        #[source]
        source: ManifestError,
    },
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("http client: {0}")]
    Http(#[from] reqwest::Error),
}

/// Failure of one source attempt.
#[derive(Debug, thiserror::Error)]
enum FetchError {
    #[error("download cancelled")]
    Cancelled,
    #[error("{0}")]
    Failed(String),
}

/// Terminal failure of a whole job.
#[derive(Debug, thiserror::Error)]
enum JobError {
    #[error("download cancelled")]
    Cancelled,
    #[error("{0}")]
    Failed(String),
}

impl From<std::io::Error> for JobError {
    fn from(err: std::io::Error) -> Self {
        Self::Failed(format!("io: {err}"))
    }
}

impl From<serde_json::Error> for JobError {
    fn from(err: serde_json::Error) -> Self {
        Self::Failed(format!("json: {err}"))
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    type TestGate = Arc<StdMutex<Vec<mpsc::Sender<Vec<u8>>>>>;
    use super::*;
    use crate::control::models::repo::ModelRepository;
    use axum::{
        Router,
        body::Body,
        extract::State,
        http::{HeaderMap, StatusCode, header},
        response::{IntoResponse, Response},
        routing::get,
    };
    use bicycle_protocol::manifest::{ModelManifest, ModelSource, SourceKind};
    use sha2::{Digest, Sha256};
    use std::net::SocketAddr;
    use std::time::UNIX_EPOCH;
    use std::{
        path::{Path, PathBuf},
        sync::{Arc, Mutex as StdMutex},
        time::{Duration, SystemTime},
    };

    use tokio::sync::mpsc;
    use tokio_stream::{StreamExt as _, wrappers::ReceiverStream};

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "bicycle-downloader-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sha256(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    fn manifest(id: &str, file: &str, bytes: &[u8], sources: Vec<ModelSource>) -> ModelManifest {
        ModelManifest {
            id: id.into(),
            display_name: "Demo".into(),
            model_type: bicycle_protocol::manifest::ModelType::Chat,
            family: None,
            params_b: None,
            quant: Some("Q4_K_M".into()),
            file: file.into(),
            size_bytes: bytes.len() as u64,
            sha256: sha256(bytes),
            n_ctx_max: 4096,
            n_ctx_default: None,
            chat_template: None,
            mmproj: None,
            min_ram_mb: None,
            min_free_disk_mb: None,
            llama_cpp_min_build: None,
            license: None,
            logo: None,
            sources,
        }
    }

    fn local_source(path: &Path) -> ModelSource {
        ModelSource {
            kind: SourceKind::Local,
            url: path.display().to_string(),
            priority: 0,
        }
    }

    fn open_manager(dir: &Path) -> DownloadManager {
        let repo = Arc::new(ModelRepository::open(dir.join("repo")).unwrap());
        DownloadManager::new(repo, 10).unwrap()
    }

    async fn wait_for(
        manager: &DownloadManager,
        id: &str,
        done: impl Fn(DownloadState) -> bool,
    ) -> DownloadSnapshot {
        for _ in 0..500 {
            if let Some(snapshot) = manager.get(id)
                && done(snapshot.state)
            {
                return snapshot;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("download {id} did not settle: {:?}", manager.get(id));
    }

    fn content(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8).collect()
    }

    #[tokio::test]
    async fn local_source_downloads_and_verifies() {
        let dir = temp_dir("local");
        let bytes = content(300_000);
        let src = dir.join("model.gguf");
        std::fs::write(&src, &bytes).unwrap();

        let manager = open_manager(&dir);
        let manifest = manifest("demo", "demo.gguf", &bytes, vec![local_source(&src)]);
        let initial = manager.start(manifest).unwrap();
        assert_eq!(initial.state, DownloadState::Queued);

        let done = wait_for(&manager, "demo", |s| !s.is_active()).await;
        assert_eq!(done.state, DownloadState::Done, "{done:?}");
        assert_eq!(done.received_bytes, bytes.len() as u64);

        let model_dir = dir.join("repo").join("models").join("demo");
        assert_eq!(std::fs::read(model_dir.join("demo.gguf")).unwrap(), bytes);
        assert!(!model_dir.join("demo.gguf.part").exists());
        assert!(model_dir.join(VERIFIED_MARKER).exists());
        assert!(manager.usage_bytes() >= bytes.len() as u64);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn local_directories_are_preferred_over_the_network() {
        let dir = temp_dir("local-dir");
        let bytes = content(50_000);
        let local = dir.join("local-mirror");
        std::fs::create_dir_all(local.join("demo")).unwrap();
        std::fs::write(local.join("demo").join("demo.gguf"), &bytes).unwrap();

        // The manifest only knows an unreachable network source.
        let manifest = manifest(
            "demo",
            "demo.gguf",
            &bytes,
            vec![ModelSource {
                kind: SourceKind::Hf,
                url: "http://127.0.0.1:1/unreachable.gguf".into(),
                priority: 0,
            }],
        );
        let manager = open_manager(&dir).with_local_dirs(vec![local]);
        manager.start(manifest).unwrap();
        let done = wait_for(&manager, "demo", |s| !s.is_active()).await;
        assert_eq!(done.state, DownloadState::Done, "{done:?}");
        assert_eq!(
            std::fs::read(dir.join("repo/models/demo/demo.gguf")).unwrap(),
            bytes
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn resumes_from_partial_file() {
        let dir = temp_dir("resume");
        let bytes = content(200_000);
        let src = dir.join("model.gguf");
        std::fs::write(&src, &bytes).unwrap();

        let manager = open_manager(&dir);
        let model_dir = dir.join("repo").join("models").join("demo");
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(model_dir.join("demo.gguf.part"), &bytes[..50_000]).unwrap();

        manager
            .start(manifest(
                "demo",
                "demo.gguf",
                &bytes,
                vec![local_source(&src)],
            ))
            .unwrap();
        let done = wait_for(&manager, "demo", |s| !s.is_active()).await;
        assert_eq!(done.state, DownloadState::Done, "{done:?}");
        assert_eq!(std::fs::read(model_dir.join("demo.gguf")).unwrap(), bytes);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn sha_mismatch_fails_and_drops_part() {
        let dir = temp_dir("mismatch");
        let bytes = content(50_000);
        let src = dir.join("model.gguf");
        std::fs::write(&src, &bytes).unwrap();

        let manager = open_manager(&dir);
        let mut manifest = manifest("demo", "demo.gguf", &bytes, vec![local_source(&src)]);
        manifest.sha256 = "0".repeat(64);
        manager.start(manifest).unwrap();

        let failed = wait_for(&manager, "demo", |s| !s.is_active()).await;
        assert_eq!(failed.state, DownloadState::Failed);
        assert!(failed.error.unwrap().contains("sha256 mismatch"));
        let model_dir = dir.join("repo").join("models").join("demo");
        assert!(!model_dir.join("demo.gguf.part").exists());
        assert!(!model_dir.join("demo.gguf").exists());

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn falls_back_to_the_next_source() {
        let dir = temp_dir("fallback");
        let bytes = content(10_000);
        let src = dir.join("model.gguf");
        std::fs::write(&src, &bytes).unwrap();

        let missing = ModelSource {
            kind: SourceKind::Local,
            url: dir.join("nope.gguf").display().to_string(),
            priority: 0,
        };
        let good = ModelSource {
            kind: SourceKind::Local,
            url: src.display().to_string(),
            priority: 1,
        };

        let manager = open_manager(&dir);
        manager
            .start(manifest("demo", "demo.gguf", &bytes, vec![good, missing]))
            .unwrap();
        let done = wait_for(&manager, "demo", |s| !s.is_active()).await;
        assert_eq!(done.state, DownloadState::Done, "{done:?}");

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn quota_is_enforced() {
        let dir = temp_dir("quota");
        let bytes = content(1024);
        let src = dir.join("model.gguf");
        std::fs::write(&src, &bytes).unwrap();

        let repo = Arc::new(ModelRepository::open(dir.join("repo")).unwrap());
        let manager = DownloadManager::new(repo, 0).unwrap();
        let err = manager
            .start(manifest(
                "demo",
                "demo.gguf",
                &bytes,
                vec![local_source(&src)],
            ))
            .unwrap_err();
        assert!(matches!(err, DownloadError::Quota { .. }));

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn rejects_duplicate_and_present_models() {
        let dir = temp_dir("duplicate");
        let bytes = content(1024);
        let src = dir.join("model.gguf");
        std::fs::write(&src, &bytes).unwrap();

        let manager = open_manager(&dir);
        manager
            .start(manifest(
                "demo",
                "demo.gguf",
                &bytes,
                vec![local_source(&src)],
            ))
            .unwrap();
        let err = manager
            .start(manifest(
                "demo",
                "demo.gguf",
                &bytes,
                vec![local_source(&src)],
            ))
            .unwrap_err();
        assert!(matches!(err, DownloadError::AlreadyActive(_)));

        wait_for(&manager, "demo", |s| !s.is_active()).await;
        let err = manager
            .start(manifest(
                "demo",
                "demo.gguf",
                &bytes,
                vec![local_source(&src)],
            ))
            .unwrap_err();
        assert!(matches!(err, DownloadError::AlreadyPresent(_)));

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn delete_clears_cache_but_keeps_repository_json() {
        let dir = temp_dir("delete");
        let bytes = content(1024);
        let src = dir.join("model.gguf");
        std::fs::write(&src, &bytes).unwrap();
        let manifest = manifest("demo", "demo.gguf", &bytes, vec![local_source(&src)]);

        // The catalog is the repository's source of truth for the model.
        let repo_dir = dir.join("repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        let builtin: serde_json::Value =
            serde_json::from_str(crate::control::models::catalog::DEFAULT_CATALOG).unwrap();
        std::fs::write(
            repo_dir.join(crate::control::models::catalog::CATALOG_FILE),
            serde_json::to_string_pretty(&serde_json::json!({
                "catalog_version": builtin["catalog_version"],
                "models": [manifest],
            }))
            .unwrap(),
        )
        .unwrap();
        let repo = Arc::new(ModelRepository::open(repo_dir.clone()).unwrap());
        repo.load_catalog().unwrap();
        let manager = DownloadManager::new(repo.clone(), 10).unwrap();

        manager.start(manifest).unwrap();
        wait_for(&manager, "demo", |s| !s.is_active()).await;

        let model_dir = repo_dir.join("models").join("demo");
        assert!(model_dir.join("demo.gguf").exists());

        let err = manager
            .delete("demo", &["demo".to_owned()])
            .await
            .unwrap_err();
        assert!(matches!(err, DownloadError::InUse(_)));

        manager.delete("demo", &[]).await.unwrap();

        // Only the cache is gone; the manifest and the catalog entry stay.
        assert!(model_dir.join("manifest.json").exists());
        assert!(!model_dir.join("demo.gguf").exists());
        assert!(!model_dir.join("demo.gguf.part").exists());
        assert!(!model_dir.join(VERIFIED_MARKER).exists());
        assert!(repo.get("demo").is_some());
        assert!(manager.get("demo").is_none());
        let catalog =
            std::fs::read_to_string(repo_dir.join(crate::control::models::catalog::CATALOG_FILE))
                .unwrap();
        assert!(catalog.contains("\"demo\""));

        // The model can be downloaded again from the same repository entry.
        manager.start(repo.get("demo").unwrap()).unwrap();
        let done = wait_for(&manager, "demo", |s| !s.is_active()).await;
        assert_eq!(done.state, DownloadState::Done, "{done:?}");
        manager.delete("demo", &[]).await.unwrap();

        // Deleting a model that has no files is a no-op, not an error.
        manager.delete("missing", &[]).await.unwrap();
        // An id that could escape the repository directory is rejected.
        assert!(matches!(
            manager.delete("../escape", &[]).await,
            Err(DownloadError::InvalidManifest { .. })
        ));

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn local_path_forms() {
        assert_eq!(
            local_path("D:/models/x.gguf").unwrap(),
            PathBuf::from("D:/models/x.gguf")
        );
        assert_eq!(
            local_path("/home/me/x.gguf").unwrap(),
            PathBuf::from("/home/me/x.gguf")
        );
        assert_eq!(local_path("http://pc/x.gguf"), None);
        let file_url = local_path("file:///home/me/x.gguf").unwrap();
        assert!(file_url.ends_with("x.gguf"));
    }

    #[tokio::test]
    async fn records_survive_restart() {
        let dir = temp_dir("records");
        let bytes = content(20_000);
        let src = dir.join("model.gguf");
        std::fs::write(&src, &bytes).unwrap();

        let manager = open_manager(&dir);
        manager
            .start(manifest(
                "demo",
                "demo.gguf",
                &bytes,
                vec![local_source(&src)],
            ))
            .unwrap();
        wait_for(&manager, "demo", |s| !s.is_active()).await;
        assert!(dir.join("repo").join(RECORDS_FILE).exists());
        drop(manager);

        // A fresh manager on the same repository restores the record.
        let restarted = open_manager(&dir);
        let record = restarted.get("demo").expect("finished record restored");
        assert_eq!(record.state, DownloadState::Done);
        assert_eq!(record.received_bytes, bytes.len() as u64);
        assert_eq!(record.total_bytes, bytes.len() as u64);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn orphan_partials_are_restored_and_resumed() {
        let dir = temp_dir("partial-records");
        let bytes = content(50_000);
        let src = dir.join("model.gguf");
        std::fs::write(&src, &bytes).unwrap();

        // Manifest plus a partial cache, but no records file.
        let repo = Arc::new(ModelRepository::open(dir.join("repo")).unwrap());
        repo.upsert(manifest(
            "demo",
            "demo.gguf",
            &bytes,
            vec![local_source(&src)],
        ));
        let model_dir = dir.join("repo").join("models").join("demo");
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(model_dir.join("demo.gguf.part"), &bytes[..12_000]).unwrap();

        let manager = DownloadManager::new(repo, 10).unwrap();
        let record = manager.get("demo").expect("orphan partial restored");
        assert_eq!(record.state, DownloadState::Failed);
        assert_eq!(record.received_bytes, 12_000);
        assert!(record.error.unwrap().contains("继续"));

        // Starting the download resumes from the cached bytes.
        manager
            .start(manifest(
                "demo",
                "demo.gguf",
                &bytes,
                vec![local_source(&src)],
            ))
            .unwrap();
        let done = wait_for(&manager, "demo", |s| !s.is_active()).await;
        assert_eq!(done.state, DownloadState::Done, "{done:?}");
        assert_eq!(std::fs::read(model_dir.join("demo.gguf")).unwrap(), bytes);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn stale_partials_are_cleaned_at_startup() {
        let dir = temp_dir("stale");
        let repo = Arc::new(ModelRepository::open(dir.join("repo")).unwrap());
        let model_dir = dir.join("repo").join("models").join("demo");
        std::fs::create_dir_all(&model_dir).unwrap();
        let part = model_dir.join("demo.gguf.part");
        std::fs::write(&part, b"old").unwrap();
        let old = SystemTime::now() - STALE_PART_AGE - Duration::from_secs(60);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&part)
            .unwrap()
            .set_modified(old)
            .unwrap();

        let _manager = DownloadManager::new(repo, 10).unwrap();
        assert!(!part.exists(), "stale partial cache should be dropped");

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn clear_finished_keeps_the_model_file() {
        let dir = temp_dir("clear");
        let bytes = content(1024);
        let src = dir.join("model.gguf");
        std::fs::write(&src, &bytes).unwrap();

        let manager = open_manager(&dir);
        manager
            .start(manifest(
                "demo",
                "demo.gguf",
                &bytes,
                vec![local_source(&src)],
            ))
            .unwrap();
        wait_for(&manager, "demo", |s| !s.is_active()).await;

        assert_eq!(manager.clear_finished(), 1);
        assert!(manager.get("demo").is_none());
        assert!(
            dir.join("repo")
                .join("models")
                .join("demo")
                .join("demo.gguf")
                .exists()
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    // ------------------------------------------------------------------
    // HTTP sources
    // ------------------------------------------------------------------

    #[derive(Clone)]
    struct HttpState {
        bytes: Arc<Vec<u8>>,
        /// Delay between chunks, to keep a transfer observable.
        delay: Duration,
        range_requests: Arc<StdMutex<Vec<String>>>,
        /// Answer 200 with the whole file even when a Range is requested.
        ignore_range: bool,
        /// When set, response bodies stay open until the test drops the
        /// senders collected here.
        gate: Option<TestGate>,
    }

    async fn http_handler(State(state): State<HttpState>, headers: HeaderMap) -> Response {
        let range = headers
            .get(header::RANGE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        if let Some(range) = &range {
            state.range_requests.lock().unwrap().push(range.clone());
        }
        let start = if state.ignore_range {
            0
        } else {
            range
                .as_deref()
                .and_then(|r| r.strip_prefix("bytes="))
                .and_then(|r| r.split('-').next())
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0)
        };
        let bytes = state.bytes[start.min(state.bytes.len())..].to_vec();
        let partial = range.is_some() && !state.ignore_range;
        let status = if partial && start < state.bytes.len() {
            StatusCode::PARTIAL_CONTENT
        } else if partial {
            return (StatusCode::RANGE_NOT_SATISFIABLE, "range").into_response();
        } else {
            StatusCode::OK
        };

        if let Some(gate) = &state.gate {
            let (tx, rx) = mpsc::channel::<Vec<u8>>(8);
            gate.lock().unwrap().push(tx);
            let stream = ReceiverStream::new(rx).map(Ok::<_, std::convert::Infallible>);
            return (status, Body::from_stream(stream)).into_response();
        }

        if state.delay.is_zero() {
            return (status, bytes).into_response();
        }
        let (tx, rx) = mpsc::channel::<Vec<u8>>(8);
        let delay = state.delay;
        tokio::spawn(async move {
            for chunk in bytes.chunks(16 * 1024) {
                if tx.send(chunk.to_vec()).await.is_err() {
                    return;
                }
                tokio::time::sleep(delay).await;
            }
        });
        let stream = ReceiverStream::new(rx).map(Ok::<_, std::convert::Infallible>);
        (status, Body::from_stream(stream)).into_response()
    }

    async fn spawn_http(state: HttpState) -> SocketAddr {
        let app = Router::new()
            .route("/model.gguf", get(http_handler))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        addr
    }

    fn http_state(bytes: Vec<u8>) -> HttpState {
        HttpState {
            bytes: Arc::new(bytes),
            delay: Duration::ZERO,
            range_requests: Arc::new(StdMutex::new(Vec::new())),
            ignore_range: false,
            gate: None,
        }
    }

    #[tokio::test]
    async fn http_source_resumes_with_range() {
        let dir = temp_dir("http-range");
        let bytes = content(100_000);
        let state = http_state(bytes.clone());
        let ranges = state.range_requests.clone();
        let addr = spawn_http(state).await;
        let url = format!("http://{addr}/model.gguf");

        let manager = open_manager(&dir);
        let model_dir = dir.join("repo").join("models").join("demo");
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(model_dir.join("demo.gguf.part"), &bytes[..40_000]).unwrap();

        let source = ModelSource {
            kind: SourceKind::Hf,
            url,
            priority: 0,
        };
        manager
            .start(manifest("demo", "demo.gguf", &bytes, vec![source]))
            .unwrap();
        let done = wait_for(&manager, "demo", |s| !s.is_active()).await;
        assert_eq!(done.state, DownloadState::Done, "{done:?}");
        assert_eq!(std::fs::read(model_dir.join("demo.gguf")).unwrap(), bytes);
        assert_eq!(ranges.lock().unwrap().as_slice(), ["bytes=40000-"]);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn http_source_restarts_when_range_is_ignored() {
        let dir = temp_dir("http-norange");
        let bytes = content(50_000);
        let mut state = http_state(bytes.clone());
        state.ignore_range = true;
        let addr = spawn_http(state).await;
        let url = format!("http://{addr}/model.gguf");

        let manager = open_manager(&dir);
        let model_dir = dir.join("repo").join("models").join("demo");
        std::fs::create_dir_all(&model_dir).unwrap();
        // Garbage prefix: the server answers 200, so it must be discarded.
        std::fs::write(model_dir.join("demo.gguf.part"), vec![0u8; 1000]).unwrap();

        let source = ModelSource {
            kind: SourceKind::Lan,
            url,
            priority: 0,
        };
        manager
            .start(manifest("demo", "demo.gguf", &bytes, vec![source]))
            .unwrap();
        let done = wait_for(&manager, "demo", |s| !s.is_active()).await;
        assert_eq!(done.state, DownloadState::Done, "{done:?}");
        assert_eq!(std::fs::read(model_dir.join("demo.gguf")).unwrap(), bytes);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn preferred_source_is_tried_first() {
        let dir = temp_dir("preferred");
        let bytes = content(20_000);
        let state_a = http_state(bytes.clone());
        let ranges_a = state_a.range_requests.clone();
        let addr_a = spawn_http(state_a).await;
        let state_b = http_state(bytes.clone());
        let addr_b = spawn_http(state_b).await;
        let url_b = format!("http://{addr_b}/model.gguf");

        let source_a = ModelSource {
            kind: SourceKind::Hf,
            url: format!("http://{addr_a}/model.gguf"),
            priority: 0,
        };
        let source_b = ModelSource {
            kind: SourceKind::Hf,
            url: format!("http://{addr_b}/model.gguf"),
            priority: 1,
        };
        let manifest = manifest("demo", "demo.gguf", &bytes, vec![source_a, source_b]);

        // A source that is not in the manifest is rejected, not silently used.
        let manager = open_manager(&dir);
        let err = manager
            .start_with_source(manifest.clone(), Some("http://elsewhere/model.gguf"))
            .unwrap_err();
        assert!(matches!(err, DownloadError::UnknownSource(_)));

        // The lower-priority source is used first because the caller chose it.
        manager.start_with_source(manifest, Some(&url_b)).unwrap();
        let done = wait_for(&manager, "demo", |s| !s.is_active()).await;
        assert_eq!(done.state, DownloadState::Done, "{done:?}");
        assert_eq!(done.source.as_deref(), Some(url_b.as_str()));
        assert!(
            ranges_a.lock().unwrap().is_empty(),
            "source A must not be touched"
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn probes_every_source_without_downloading() {
        let dir = temp_dir("probe");
        let bytes = content(10_000);
        let local = dir.join("local.gguf");
        std::fs::write(&local, &bytes).unwrap();
        let addr = spawn_http(http_state(bytes.clone())).await;

        let manifest = manifest(
            "demo",
            "demo.gguf",
            &bytes,
            vec![
                ModelSource {
                    kind: SourceKind::Hf,
                    url: format!("http://{addr}/model.gguf"),
                    priority: 0,
                },
                ModelSource {
                    kind: SourceKind::Hf,
                    url: "http://127.0.0.1:1/unreachable.gguf".into(),
                    priority: 1,
                },
                local_source(&local),
                local_source(&dir.join("missing.gguf")),
            ],
        );
        let manager = open_manager(&dir);
        let probes = manager.probe_sources(&manifest).await;
        assert_eq!(probes.len(), 4);
        let probe = |url: &str| {
            probes
                .iter()
                .find(|probe| probe.url == url)
                .unwrap_or_else(|| panic!("no probe for {url}"))
        };
        // The working HTTP source is reachable, the dead one is not.
        let http_url = &manifest.sources[0].url;
        assert!(probe(http_url).reachable, "{:?}", probe(http_url));
        assert_eq!(probe(http_url).status, Some(206));
        let dead_url = &manifest.sources[1].url;
        assert!(!probe(dead_url).reachable, "{:?}", probe(dead_url));
        assert!(probe(dead_url).error.is_some());
        assert!(probe(&local.display().to_string()).reachable);
        assert!(!probe(&dir.join("missing.gguf").display().to_string()).reachable);
        // Nothing was written to the repository.
        assert!(!dir.join("repo/models/demo/demo.gguf").exists());

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn cancel_stops_a_running_download() {
        let dir = temp_dir("cancel");
        let bytes = content(100_000);
        let mut state = http_state(bytes.clone());
        state.gate = Some(Arc::new(StdMutex::new(Vec::new())));
        let gate = state.gate.clone().unwrap();
        let addr = spawn_http(state).await;
        let url = format!("http://{addr}/model.gguf");

        let manager = open_manager(&dir);
        let source = ModelSource {
            kind: SourceKind::Lan,
            url,
            priority: 0,
        };
        manager
            .start(manifest("demo", "demo.gguf", &bytes, vec![source]))
            .unwrap();
        wait_for(&manager, "demo", |s| s == DownloadState::Downloading).await;
        let part = dir
            .join("repo")
            .join("models")
            .join("demo")
            .join("demo.gguf.part");
        for _ in 0..300 {
            if part.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            part.exists(),
            "the transfer should have opened the partial file"
        );

        assert!(manager.cancel("demo").is_some());
        let cancelled = wait_for(&manager, "demo", |s| !s.is_active()).await;
        assert_eq!(cancelled.state, DownloadState::Cancelled);
        assert!(manager.cancel("demo").is_none());
        // The partial file is kept for a later resume.
        assert!(part.exists());
        drop(gate);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn concurrency_is_capped() {
        let dir = temp_dir("concurrency");
        let bytes = content(10_000);
        let mut state = http_state(bytes.clone());
        state.gate = Some(Arc::new(StdMutex::new(Vec::new())));
        let addr = spawn_http(state).await;

        let manager = open_manager(&dir);
        for id in ["a", "b", "c"] {
            let source = ModelSource {
                kind: SourceKind::Lan,
                url: format!("http://{addr}/model.gguf"),
                priority: 0,
            };
            manager
                .start(manifest(id, "demo.gguf", &bytes, vec![source]))
                .unwrap();
        }

        let running = || {
            manager
                .list()
                .iter()
                .filter(|s| s.state == DownloadState::Downloading)
                .count()
        };
        for _ in 0..300 {
            if running() == MAX_CONCURRENT_DOWNLOADS {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(running(), MAX_CONCURRENT_DOWNLOADS);
        let queued = manager
            .list()
            .iter()
            .filter(|s| s.state == DownloadState::Queued)
            .count();
        assert_eq!(queued, 1);

        for id in ["a", "b", "c"] {
            manager.cancel(id);
        }
        for id in ["a", "b", "c"] {
            wait_for(&manager, id, |s| !s.is_active()).await;
        }

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wrong_size_final_file_is_not_considered_downloaded_and_gets_replaced() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let dir = temp_dir("wrong-size-final");
            let src_bytes = content(8_192);
            let src_file = dir.join("src.gguf");
            std::fs::write(&src_file, &src_bytes).unwrap();

            let manager = open_manager(&dir);
            let m = manifest(
                "demo",
                "demo.gguf",
                &src_bytes,
                vec![local_source(&src_file)],
            );
            let model_dir = dir.join("repo").join("models").join("demo");
            std::fs::create_dir_all(&model_dir).unwrap();
            std::fs::write(model_dir.join("demo.gguf"), vec![0u8; 1_024]).unwrap();

            assert!(!manager.inner.repo.is_downloaded(&m));
            manager.start(m.clone()).unwrap();
            let snapshot = wait_for(&manager, "demo", |s| !s.is_active()).await;
            assert_eq!(snapshot.state, DownloadState::Done, "{snapshot:?}");
            assert!(manager.inner.repo.is_downloaded(&m));
            assert_eq!(
                std::fs::read(model_dir.join("demo.gguf")).unwrap(),
                src_bytes
            );

            std::fs::remove_dir_all(dir).unwrap();
        });
    }

    #[tokio::test]
    async fn rank_network_sources_keeps_local_first_and_reachable_before_unreachable() {
        let dir = temp_dir("rank-sources");
        let manager = open_manager(&dir);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // Minimal HTTP/1.1 responder for range probes.
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
                    let mut buf = [0u8; 512];
                    if socket.read(&mut buf).await.unwrap_or(0) > 0 {
                        let _ = socket
                            .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                });
            }
        });

        // Reserve an unused localhost port and close it: connections fail fast.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);

        let sources = vec![
            ModelSource {
                kind: SourceKind::Hf,
                url: format!("http://{closed_addr}/dead.gguf"),
                priority: 0,
            },
            ModelSource {
                kind: SourceKind::Hf,
                url: format!("http://{addr}/ok.gguf"),
                priority: 2,
            },
            ModelSource {
                kind: SourceKind::Local,
                url: "/tmp/local.gguf".into(),
                priority: 9,
            },
        ];
        let ranked = manager
            .inner
            .rank_network_sources("demo", sources.clone())
            .await;
        assert_eq!(ranked.len(), sources.len());
        assert_eq!(ranked[0].kind, SourceKind::Local);
        assert_eq!(ranked[1].url, format!("http://{addr}/ok.gguf"));
        assert_eq!(ranked[2].url, format!("http://{closed_addr}/dead.gguf"));

        server.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
