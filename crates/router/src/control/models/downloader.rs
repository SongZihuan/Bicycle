//! PC-side model downloader: fills the repository from manifest sources.
//!
//! Behavior follows `docs/architecture.md` §6.4:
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
        let final_path = self.final_path(&manifest);
        if final_path.is_file() {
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

    fn final_path(&self, manifest: &ModelManifest) -> PathBuf {
        self.model_dir(&manifest.id).join(&manifest.file)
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
                    let digest = hex::encode(&hasher.finalize());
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
        if final_path.is_file() {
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

