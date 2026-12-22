//! Phone-side model sync: pull one GGUF from the router's file server.
//!
//! One `SyncRequest` is one task: check quota (evicting LRU models), resume
//! `<file>.part` over HTTP Range, hash while writing, verify sha256, then
//! atomically install the file and report `SyncProgress` frames
//! (docs/worker-protocol.md §6.2).

use std::{
    fmt,
    path::Path,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use bicycle_protocol::v1::{
    DeviceStatus, SyncPhase, SyncProgress, SyncRequest, WorkerMessage, worker_message,
};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;

use crate::{
    store::ModelStore,
    sync_hash::{HashCheckpoint, ResumableSha256},
};

/// Suffix of an incomplete model file.
pub const PART_SUFFIX: &str = ".part";
/// Suffix of the resumable hash checkpoint kept next to a `.part` file.
pub const HASH_SUFFIX: &str = ".hash";
/// Marker written after a successful hash check.
pub const VERIFIED_MARKER: &str = ".verified";
/// Read/write buffer for model data.
const CHUNK_SIZE: usize = 256 * 1024;
/// How often the running hash state is persisted while downloading.
const HASH_CHECKPOINT_BYTES: u64 = 64 * 1024 * 1024;
/// Progress frames are coalesced to this interval.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
/// A source that sends nothing for this long is abandoned.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Optional platform hook that receives every `SyncProgress` update.
///
/// The Android app uses it to drive the download progress notification; the
/// frames are still sent to the router, so `ProgressSink::default()` keeps the
/// previous behavior.
#[derive(Clone, Default)]
pub struct ProgressSink(Option<Arc<dyn Fn(&SyncProgress) + Send + Sync>>);

impl ProgressSink {
    pub fn new(callback: impl Fn(&SyncProgress) + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(callback)))
    }

    fn emit(&self, progress: &SyncProgress) {
        if let Some(callback) = &self.0 {
            callback(progress);
        }
    }
}

impl fmt::Debug for ProgressSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ProgressSink")
            .field(&self.0.is_some())
            .finish()
    }
}

/// Run one sync request to completion, reporting `SyncProgress` frames on
/// `out_tx` and refreshing the router's `DeviceStatus` when models change.
pub async fn run_sync(
    request_id: String,
    request: SyncRequest,
    store: Arc<StdMutex<ModelStore>>,
    installed: Arc<StdMutex<Vec<String>>>,
    cancel: CancellationToken,
    out_tx: mpsc::Sender<WorkerMessage>,
    progress_sink: ProgressSink,
    base_status: DeviceStatus,
) {
    let mut seq = 0u64;
    let result = sync_model(
        &request,
        &store,
        &installed,
        &cancel,
        &out_tx,
        &progress_sink,
        &request_id,
        &mut seq,
    )
    .await;

    let model_id = request
        .model
        .as_ref()
        .map(|model| model.id.clone())
        .unwrap_or_default();
    match result {
        Ok(evicted) => {
            progress(
                &out_tx,
                &request_id,
                &mut seq,
                &progress_sink,
                &model_id,
                request.model.as_ref().map(|m| m.size_bytes).unwrap_or(0),
                request.model.as_ref().map(|m| m.size_bytes).unwrap_or(0),
                SyncPhase::Done,
                "",
                evicted,
                &request.download_url,
            )
            .await;

            // The router only learns about new models through DeviceStatus.
            let mut status = base_status;
            status.installed_models = installed.lock().expect("installed models poisoned").clone();
            let _ = out_tx
                .send(WorkerMessage::session(worker_message::Body::Status(status)))
                .await;
        }
        Err(SyncFailure::Cancelled) => {
            // Release the record, otherwise state.json keeps it `Syncing`.
            if let Some(model) = &request.model {
                let mut store = store.lock().expect("model store poisoned");
                store.fail_sync(&model.id);
                persist_store(&store);
            }
            progress(
                &out_tx,
                &request_id,
                &mut seq,
                &progress_sink,
                &model_id,
                0,
                0,
                SyncPhase::Failed,
                "cancelled",
                Vec::new(),
                &request.download_url,
            )
            .await;
        }
        Err(SyncFailure::Failed(message)) => {
            if let Some(model) = &request.model {
                let mut store = store.lock().expect("model store poisoned");
                store.fail_sync(&model.id);
                persist_store(&store);
            }
            progress(
                &out_tx,
                &request_id,
                &mut seq,
                &progress_sink,
                &model_id,
                0,
                0,
                SyncPhase::Failed,
                &message,
                Vec::new(),
                &request.download_url,
            )
            .await;
        }
    }
}

async fn sync_model(
    request: &SyncRequest,
    store: &Arc<StdMutex<ModelStore>>,
    installed: &Arc<StdMutex<Vec<String>>>,
    cancel: &CancellationToken,
    out_tx: &mpsc::Sender<WorkerMessage>,
    progress_sink: &ProgressSink,
    request_id: &str,
    seq: &mut u64,
) -> Result<Vec<String>, SyncFailure> {
    let model = request
        .model
        .as_ref()
        .ok_or_else(|| failed("sync request without model info"))?;
    if model.file.is_empty() || model.size_bytes == 0 || model.sha256.is_empty() {
        return Err(failed("invalid model info"));
    }
    // The id and file name come from the router's manifest but are joined
    // into local paths here: treat them like any other untrusted input.
    if !bicycle_protocol::manifest::is_valid_id(&model.id) {
        return Err(failed(format!("invalid model id {:?}", model.id)));
    }
    if !is_plain_model_file(&model.file) {
        return Err(failed(format!("invalid model file {:?}", model.file)));
    }

    let root = store
        .lock()
        .expect("model store poisoned")
        .root()
        .to_path_buf();
    let dir = root.join(&model.id);
    fs::create_dir_all(&dir).await.map_err(io_failure)?;
    let final_path = dir.join(&model.file);
    let part_path = dir.join(format!("{}{PART_SUFFIX}", model.file));
    let checkpoint_path = dir.join(format!("{}{PART_SUFFIX}{HASH_SUFFIX}", model.file));

    if final_path.is_file() {
        // Already installed: refresh bookkeeping and report success.
        let _ = fs::remove_file(&checkpoint_path).await;
        let mut store = store.lock().expect("model store poisoned");
        let _ = store.begin_sync(&model.id, model.size_bytes, now_unix());
        let _ = store.finish_sync(&model.id, now_unix());
        persist_store(&store);
        drop(store);
        let mut installed = installed.lock().expect("installed models poisoned");
        if !installed.contains(&model.id) {
            installed.push(model.id.clone());
        }
        return Ok(Vec::new());
    }

    // Reserve quota, evicting the least recently used models.
    let evicted = {
        let mut store = store.lock().expect("model store poisoned");
        let evicted = store
            .begin_sync(&model.id, model.size_bytes, now_unix())
            .map_err(|err| failed(err.to_string()))?;
        persist_store(&store);
        evicted
    };
    for id in &evicted {
        let _ = fs::remove_dir_all(root.join(id)).await;
    }
    // The router trusts the installed list: an evicted model must vanish
    // from it or a later load would be placed on a file that is gone.
    if !evicted.is_empty() {
        installed
            .lock()
            .expect("installed models poisoned")
            .retain(|id| !evicted.contains(id));
    }

    let (hasher, received) = fetch(
        request,
        model,
        &part_path,
        &checkpoint_path,
        cancel,
        out_tx,
        progress_sink,
        request_id,
        seq,
    )
    .await?;
    if received != model.size_bytes {
        return Err(failed(format!(
            "size mismatch: got {received} bytes, expected {}",
            model.size_bytes
        )));
    }

    progress(
        out_tx,
        request_id,
        seq,
        progress_sink,
        &model.id,
        received,
        model.size_bytes,
        SyncPhase::Verifying,
        "",
        Vec::new(),
        &request.download_url,
    )
    .await;

    let digest = hex_digest(&hasher.finalize());
    if digest != model.sha256 {
        let _ = fs::remove_file(&part_path).await;
        let _ = fs::remove_file(&checkpoint_path).await;
        return Err(failed(format!(
            "sha256 mismatch: got {digest}, expected {}",
            model.sha256
        )));
    }

    fs::rename(&part_path, &final_path)
        .await
        .map_err(io_failure)?;
    let _ = fs::remove_file(&checkpoint_path).await;
    fs::write(dir.join(VERIFIED_MARKER), digest.as_bytes())
        .await
        .map_err(io_failure)?;
    {
        let mut store = store.lock().expect("model store poisoned");
        store
            .finish_sync(&model.id, now_unix())
            .map_err(|err| failed(err.to_string()))?;
        persist_store(&store);
    }
    {
        let mut installed = installed.lock().expect("installed models poisoned");
        if !installed.contains(&model.id) {
            installed.push(model.id.clone());
        }
    }
    Ok(evicted)
}

/// Stream the model file into `.part`, resuming from its current length.
///
/// The running hash is checkpointed every [`HASH_CHECKPOINT_BYTES`], so a
/// reconnect resumes from the last checkpoint (truncating at most that much
/// already-downloaded data) instead of hashing the whole prefix again.
#[allow(clippy::too_many_arguments)]
async fn fetch(
    request: &SyncRequest,
    model: &bicycle_protocol::v1::ModelInfo,
    part_path: &Path,
    checkpoint_path: &Path,
    cancel: &CancellationToken,
    out_tx: &mpsc::Sender<WorkerMessage>,
    progress_sink: &ProgressSink,
    request_id: &str,
    seq: &mut u64,
) -> Result<(ResumableSha256, u64), SyncFailure> {
    // The router URL carries the device token; external mirrors never do.
    let mut candidates: Vec<(&str, Option<&str>)> = Vec::new();
    if is_http_url(&request.download_url) {
        candidates.push((&request.download_url, Some(&request.download_token)));
    }
    for url in &request.mirror_urls {
        if is_http_url(url) && !candidates.iter().any(|(known, _)| *known == url) {
            candidates.push((url, None));
        }
    }

    let mut last_error = failed("sync request without a usable download url");
    for (url, token) in candidates {
        match fetch_from(
            url,
            token,
            model,
            part_path,
            checkpoint_path,
            cancel,
            out_tx,
            progress_sink,
            request_id,
            seq,
        )
        .await
        {
            Ok(done) => return Ok(done),
            Err(SyncFailure::Cancelled) => return Err(SyncFailure::Cancelled),
            Err(err) => last_error = err,
        }
    }
    Err(last_error)
}

/// Only plain HTTP(S) URLs are fetched: a mirror string must not make the
/// worker read local files (or hand the token to another scheme).
fn is_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

#[allow(clippy::too_many_arguments)]
async fn fetch_from(
    url: &str,
    token: Option<&str>,
    model: &bicycle_protocol::v1::ModelInfo,
    part_path: &Path,
    checkpoint_path: &Path,
    cancel: &CancellationToken,
    out_tx: &mpsc::Sender<WorkerMessage>,
    progress_sink: &ProgressSink,
    request_id: &str,
    seq: &mut u64,
) -> Result<(ResumableSha256, u64), SyncFailure> {
    bicycle_protocol::tls::install_crypto_provider();
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .build()
        .map_err(|err| failed(format!("http client: {err}")))?;

    let (mut hasher, mut offset) = resume_hash(part_path, checkpoint_path)
        .await
        .map_err(io_failure)?;

    let mut req = client.get(url);
    if offset > 0 {
        req = req.header(reqwest::header::RANGE, format!("bytes={offset}-"));
    }
    if let Some(token) = token.filter(|token| !token.is_empty()) {
        req = req.bearer_auth(token);
    }

    let response = tokio::select! {
        _ = cancel.cancelled() => return Err(SyncFailure::Cancelled),
        result = tokio::time::timeout(STALL_TIMEOUT, req.send()) => match result {
            Err(_) => return Err(failed("connect timed out")),
            Ok(Err(err)) => return Err(failed(format!("download: {err}"))),
            Ok(Ok(response)) => response,
        },
    };

    let status = response.status();
    if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && offset > 0 {
        return Ok((hasher, offset));
    }
    if !status.is_success() {
        return Err(failed(format!("download: HTTP {status}")));
    }
    let resumed = offset > 0 && status == reqwest::StatusCode::PARTIAL_CONTENT;
    if offset > 0 && !resumed {
        let _ = fs::remove_file(part_path).await;
        let _ = fs::remove_file(checkpoint_path).await;
        hasher = ResumableSha256::new();
        offset = 0;
    }

    let mut dst = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(part_path)
        .await
        .map_err(io_failure)?;

    let mut received = offset;
    let mut last_checkpoint = offset;
    let mut response = response;
    let mut last_emit = Instant::now();
    loop {
        let chunk = tokio::select! {
            _ = cancel.cancelled() => return Err(SyncFailure::Cancelled),
            result = tokio::time::timeout(STALL_TIMEOUT, response.chunk()) => match result {
                Err(_) => return Err(failed("download stalled")),
                Ok(Err(err)) => return Err(failed(format!("download: {err}"))),
                Ok(Ok(None)) => break,
                Ok(Ok(Some(chunk))) => chunk,
            },
        };
        dst.write_all(&chunk).await.map_err(io_failure)?;
        hasher.update(&chunk);
        received += chunk.len() as u64;
        if received > model.size_bytes {
            let _ = fs::remove_file(part_path).await;
            let _ = fs::remove_file(checkpoint_path).await;
            return Err(failed(format!(
                "source is larger than the manifest ({} bytes)",
                model.size_bytes
            )));
        }
        if received - last_checkpoint >= HASH_CHECKPOINT_BYTES {
            save_checkpoint(checkpoint_path, &hasher).await;
            last_checkpoint = received;
        }
        if last_emit.elapsed() >= PROGRESS_INTERVAL {
            progress(
                out_tx,
                request_id,
                seq,
                progress_sink,
                &model.id,
                received,
                model.size_bytes,
                SyncPhase::Downloading,
                "",
                Vec::new(),
                url,
            )
            .await;
            last_emit = Instant::now();
        }
    }
    dst.flush().await.map_err(io_failure)?;
    progress(
        out_tx,
        request_id,
        seq,
        progress_sink,
        &model.id,
        received,
        model.size_bytes,
        SyncPhase::Downloading,
        "",
        Vec::new(),
        url,
    )
    .await;
    Ok((hasher, received))
}

#[allow(clippy::too_many_arguments)]
async fn progress(
    out_tx: &mpsc::Sender<WorkerMessage>,
    request_id: &str,
    seq: &mut u64,
    progress_sink: &ProgressSink,
    model_id: &str,
    received: u64,
    total: u64,
    phase: SyncPhase,
    error: &str,
    evicted: Vec<String>,
    url: &str,
) {
    *seq += 1;
    let progress = SyncProgress {
        model_id: model_id.to_owned(),
        received_bytes: received,
        total_bytes: total,
        phase: phase as i32,
        error: error.to_owned(),
        evicted_models: evicted,
        url: url.to_owned(),
    };
    // Local listeners (the Android notification) see the same updates the
    // router does.
    progress_sink.emit(&progress);
    let frame = WorkerMessage::event(
        request_id,
        *seq,
        worker_message::Body::SyncProgress(progress),
    );
    let _ = out_tx.send(frame).await;
}

/// Hasher and byte offset to continue a `.part` download from.
///
/// A valid checkpoint is preferred: the file is truncated to it (at most
/// [`HASH_CHECKPOINT_BYTES`] of data is fetched again) and hashing continues
/// from the saved state. Without one, the bytes already on disk are hashed.
async fn resume_hash(
    part_path: &Path,
    checkpoint_path: &Path,
) -> std::io::Result<(ResumableSha256, u64)> {
    let len = match fs::metadata(part_path).await {
        Ok(meta) => meta.len(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok((ResumableSha256::new(), 0));
        }
        Err(err) => return Err(err),
    };
    if len == 0 {
        return Ok((ResumableSha256::new(), 0));
    }

    if let Ok(text) = fs::read_to_string(checkpoint_path).await
        && let Ok(checkpoint) = serde_json::from_str::<HashCheckpoint>(&text)
        && checkpoint.offset <= len
        && let Some(hasher) = ResumableSha256::restore(&checkpoint)
    {
        if checkpoint.offset < len {
            let file = fs::OpenOptions::new().write(true).open(part_path).await?;
            file.set_len(checkpoint.offset).await?;
        }
        return Ok((hasher, checkpoint.offset));
    }

    let mut hasher = ResumableSha256::new();
    let mut file = fs::File::open(part_path).await?;
    let mut buffer = vec![0u8; CHUNK_SIZE];
    loop {
        let n = file.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    let offset = hasher.length();
    Ok((hasher, offset))
}

/// Persist the running hash state; a failure only costs a re-hash later.
async fn save_checkpoint(path: &Path, hasher: &ResumableSha256) {
    let Ok(json) = serde_json::to_vec(&hasher.checkpoint()) else {
        return;
    };
    let tmp = path.with_extension("hash.tmp");
    if fs::write(&tmp, json).await.is_err() {
        return;
    }
    let _ = fs::remove_file(path).await;
    if let Err(err) = fs::rename(&tmp, path).await {
        tracing::debug!(%err, "failed to save hash checkpoint");
    }
}

fn hex_digest(digest: &[u8]) -> String {
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn now_unix() -> u64 {
    bicycle_protocol::time::now_unix()
}

fn failed(message: impl Into<String>) -> SyncFailure {
    SyncFailure::Failed(message.into())
}

/// Whether `file` is a plain `.gguf` file name, safe to join into a directory.
///
/// Rejects anything with a path separator (or a drive prefix), so a manifest
/// cannot make the worker write outside the model directory.
fn is_plain_model_file(file: &str) -> bool {
    file.ends_with(".gguf") && file.len() > ".gguf".len() && !file.contains(['/', '\\', ':', '\0'])
}

fn io_failure(err: std::io::Error) -> SyncFailure {
    SyncFailure::Failed(format!("io: {err}"))
}

/// Why a sync stopped.
#[derive(Debug, thiserror::Error)]
pub enum SyncFailure {
    #[error("sync cancelled")]
    Cancelled,
    #[error("{0}")]
    Failed(String),
}

/// Persist store metadata, warning on failure instead of losing state silently.
fn persist_store(store: &ModelStore) {
    if let Err(err) = store.save() {
        tracing::warn!(%err, "cannot save model store state");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bicycle_protocol::v1::ModelInfo;
    use sha2::{Digest as _, Sha256};
    use std::net::SocketAddr;

    #[test]
    fn hex_digest_is_lowercase_hex() {
        let digest = Sha256::digest(b"GGUF");
        let hex = hex_digest(&digest);
        assert_eq!(hex.len(), 64);
        assert!(hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    }

    #[tokio::test]
    async fn resume_hash_hashes_the_part_without_a_checkpoint() {
        let dir = std::env::temp_dir().join(format!("bicycle-sync-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("x.part");
        let checkpoint = dir.join("x.part.hash");

        let (hasher, offset) = resume_hash(&part, &checkpoint).await.unwrap();
        assert_eq!(offset, 0);
        assert_eq!(hasher.length(), 0);

        std::fs::write(&part, b"hello").unwrap();
        let (hasher, offset) = resume_hash(&part, &checkpoint).await.unwrap();
        assert_eq!(offset, 5);
        assert_eq!(
            hex_digest(&hasher.finalize()),
            hex_digest(&Sha256::digest(b"hello"))
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn resume_hash_truncates_to_the_checkpoint() {
        let dir =
            std::env::temp_dir().join(format!("bicycle-sync-truncate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("x.part");
        let checkpoint_path = dir.join("x.part.hash");
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();

        let mut prefix = ResumableSha256::new();
        prefix.update(&data[..400]);
        std::fs::write(&part, &data).unwrap();
        std::fs::write(
            &checkpoint_path,
            serde_json::to_vec(&prefix.checkpoint()).unwrap(),
        )
        .unwrap();

        let (mut hasher, offset) = resume_hash(&part, &checkpoint_path).await.unwrap();
        assert_eq!(offset, 400);
        assert_eq!(std::fs::metadata(&part).unwrap().len(), 400);
        hasher.update(&data[400..]);
        assert_eq!(
            hex_digest(&hasher.finalize()),
            hex_digest(&Sha256::digest(&data))
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn resume_hash_ignores_a_checkpoint_past_the_file_end() {
        let dir = std::env::temp_dir().join(format!("bicycle-sync-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("x.part");
        let checkpoint_path = dir.join("x.part.hash");

        let mut hasher = ResumableSha256::new();
        hasher.update(b"0123456789");
        std::fs::write(&part, b"01234").unwrap();
        std::fs::write(
            &checkpoint_path,
            serde_json::to_vec(&hasher.checkpoint()).unwrap(),
        )
        .unwrap();

        let (hasher, offset) = resume_hash(&part, &checkpoint_path).await.unwrap();
        assert_eq!(offset, 5, "falls back to what is actually on disk");
        assert_eq!(hasher.length(), 5);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn model_file_names_must_be_plain_gguf() {
        assert!(is_plain_model_file("qwen2.5-7b-q4_k_m.gguf"));
        assert!(!is_plain_model_file(""));
        assert!(!is_plain_model_file(".gguf"));
        assert!(!is_plain_model_file("model.bin"));
        assert!(!is_plain_model_file("../evil.gguf"));
        assert!(!is_plain_model_file("dir/model.gguf"));
        assert!(!is_plain_model_file("dir\\model.gguf"));
        assert!(!is_plain_model_file("C:model.gguf"));
    }

    #[tokio::test]
    async fn sync_rejects_a_traversal_id_before_touching_disk() {
        let dir = std::env::temp_dir().join(format!("bicycle-sync-escape-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("models");
        let store = Arc::new(StdMutex::new(
            ModelStore::open(root.clone(), 1 << 30).unwrap(),
        ));
        let installed = Arc::new(StdMutex::new(Vec::new()));
        let (out_tx, _out_rx) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let request = SyncRequest {
            model: Some(ModelInfo {
                id: "../../escape".into(),
                file: "x.gguf".into(),
                size_bytes: 4,
                sha256: "0".repeat(64),
                ..ModelInfo::default()
            }),
            ..SyncRequest::default()
        };

        let escaped = root.join("../../escape");
        assert!(!escaped.exists());
        let mut seq = 0;
        let err = sync_model(
            &request,
            &store,
            &installed,
            &cancel,
            &out_tx,
            &ProgressSink::default(),
            "req",
            &mut seq,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, SyncFailure::Failed(_)));
        assert!(
            !escaped.exists(),
            "nothing may be written outside the model root"
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    // ------------------------------------------------------------------
    // End-to-end sync paths over a local HTTP server
    // ------------------------------------------------------------------

    fn sync_temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bicycle-sync-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn guess_sha(body: &[u8]) -> String {
        hex_digest(&Sha256::digest(body))
    }

    fn sync_request(id: &str, file: &str, body: &[u8], url: String) -> SyncRequest {
        SyncRequest {
            model: Some(ModelInfo {
                id: id.into(),
                display_name: id.into(),
                file: file.into(),
                size_bytes: body.len() as u64,
                sha256: guess_sha(body),
                ..ModelInfo::default()
            }),
            download_url: url,
            ..SyncRequest::default()
        }
    }

    /// Minimal HTTP file server honoring `Range`; records the requested
    /// offsets and the `Authorization` header (one entry per request) for
    /// resume and token-leak assertions.
    async fn spawn_file_server(
        body: Vec<u8>,
    ) -> (
        SocketAddr,
        Arc<StdMutex<Vec<Option<u64>>>>,
        Arc<StdMutex<Vec<Option<String>>>>,
        CancellationToken,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ranges = Arc::new(StdMutex::new(Vec::new()));
        let auths = Arc::new(StdMutex::new(Vec::new()));
        let stop = CancellationToken::new();
        let token = stop.clone();
        let body = Arc::new(body);
        let seen = ranges.clone();
        let seen_auth = auths.clone();
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = token.cancelled() => break,
                    accepted = listener.accept() => accepted,
                };
                let Ok((mut stream, _)) = accepted else { break };
                let body = body.clone();
                let seen = seen.clone();
                let seen_auth = seen_auth.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};

                    let mut buf = vec![0u8; 8192];
                    let mut filled = 0;
                    while filled < buf.len() && !buf[..filled].windows(4).any(|w| w == b"\r\n\r\n")
                    {
                        let n = match stream.read(&mut buf[filled..]).await {
                            Ok(n) => n,
                            Err(_) => return,
                        };
                        if n == 0 {
                            return;
                        }
                        filled += n;
                    }
                    let head = String::from_utf8_lossy(&buf[..filled]).to_string();
                    let header = |wanted: &str| {
                        head.lines().find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case(wanted)
                                .then(|| value.trim().to_owned())
                        })
                    };
                    let start = header("range").and_then(|value| {
                        value
                            .strip_prefix("bytes=")?
                            .trim_end_matches('-')
                            .parse::<usize>()
                            .ok()
                    });
                    seen.lock()
                        .expect("ranges poisoned")
                        .push(start.map(|s| s as u64));
                    seen_auth
                        .lock()
                        .expect("auths poisoned")
                        .push(header("authorization"));
                    let (status, slice, range_header) = match start {
                        Some(start) if start < body.len() => (
                            "206 Partial Content",
                            &body[start..],
                            format!(
                                "Content-Range: bytes {start}-{}/{}\r\n",
                                body.len() - 1,
                                body.len()
                            ),
                        ),
                        _ => ("200 OK", &body[..], String::new()),
                    };
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{range_header}Connection: close\r\n\r\n",
                        slice.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(slice).await;
                });
            }
        });
        (addr, ranges, auths, stop)
    }

    /// Run a sync and collect the progress frames it reported.
    async fn run_and_collect(
        request: SyncRequest,
        store: Arc<StdMutex<ModelStore>>,
        installed: Arc<StdMutex<Vec<String>>>,
        cancel: CancellationToken,
    ) -> Vec<SyncProgress> {
        let (tx, mut rx) = mpsc::channel(64);
        run_sync(
            "req-1".into(),
            request,
            store,
            installed,
            cancel,
            tx,
            ProgressSink::default(),
            DeviceStatus::default(),
        )
        .await;
        let mut progresses = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            if let Some(worker_message::Body::SyncProgress(progress)) = frame.body {
                progresses.push(progress);
            }
        }
        progresses
    }

    fn phase(progress: &SyncProgress) -> SyncPhase {
        SyncPhase::try_from(progress.phase).unwrap()
    }

    #[tokio::test]
    async fn sync_downloads_and_installs_a_model() {
        use bicycle_protocol::state::DiskState;

        let body: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let (addr, _, auths, stop) = spawn_file_server(body.clone()).await;
        let dir = sync_temp_dir("ok");
        let store = Arc::new(StdMutex::new(
            ModelStore::open(dir.join("models"), 1 << 30).unwrap(),
        ));
        let installed = Arc::new(StdMutex::new(Vec::new()));
        let url = format!("http://{addr}/demo/demo.gguf");
        let mut request = sync_request("demo", "demo.gguf", &body, url.clone());
        request.download_token = "device-secret".into();

        let progresses = run_and_collect(
            request,
            store.clone(),
            installed.clone(),
            CancellationToken::new(),
        )
        .await;

        assert_eq!(phase(progresses.last().unwrap()), SyncPhase::Done);
        assert!(
            progresses.iter().all(|progress| progress.url == url),
            "every progress frame reports the URL the bytes come from"
        );
        assert_eq!(
            std::fs::read(dir.join("models/demo/demo.gguf")).unwrap(),
            body
        );
        assert!(
            store
                .lock()
                .unwrap()
                .get("demo")
                .is_some_and(|record| record.state == DiskState::Present)
        );
        assert_eq!(*installed.lock().unwrap(), vec!["demo".to_owned()]);
        assert_eq!(
            *auths.lock().unwrap(),
            vec![Some("Bearer device-secret".to_owned())],
            "the router URL receives the device token"
        );

        stop.cancel();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sync_falls_back_to_mirrors_without_leaking_the_token() {
        let body: Vec<u8> = (0..8_000u32).map(|i| (i % 251) as u8).collect();
        let (addr, _, auths, stop) = spawn_file_server(body.clone()).await;
        let dir = sync_temp_dir("mirror");
        let store = Arc::new(StdMutex::new(
            ModelStore::open(dir.join("models"), 1 << 30).unwrap(),
        ));
        let installed = Arc::new(StdMutex::new(Vec::new()));
        let mut request = sync_request(
            "demo",
            "demo.gguf",
            &body,
            "http://127.0.0.1:1/unreachable".to_owned(),
        );
        request.download_token = "device-secret".into();
        request.mirror_urls = vec![format!("http://{addr}/demo/demo.gguf")];

        let progresses = run_and_collect(request, store, installed, CancellationToken::new()).await;

        assert_eq!(phase(progresses.last().unwrap()), SyncPhase::Done);
        assert_eq!(
            std::fs::read(dir.join("models/demo/demo.gguf")).unwrap(),
            body
        );
        assert_eq!(
            *auths.lock().unwrap(),
            vec![None],
            "the device token must never be sent to an external mirror"
        );

        stop.cancel();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sync_resumes_a_partial_file_with_range() {
        let body: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
        let (addr, ranges, _, stop) = spawn_file_server(body.clone()).await;
        let dir = sync_temp_dir("resume");
        let models = dir.join("models");
        std::fs::create_dir_all(models.join("demo")).unwrap();
        std::fs::write(models.join("demo/demo.gguf.part"), &body[..7_000]).unwrap();
        let store = Arc::new(StdMutex::new(ModelStore::open(models, 1 << 30).unwrap()));
        let installed = Arc::new(StdMutex::new(Vec::new()));
        let request = sync_request(
            "demo",
            "demo.gguf",
            &body,
            format!("http://{addr}/demo/demo.gguf"),
        );

        let progresses = run_and_collect(request, store, installed, CancellationToken::new()).await;

        assert_eq!(phase(progresses.last().unwrap()), SyncPhase::Done);
        assert_eq!(
            std::fs::read(dir.join("models/demo/demo.gguf")).unwrap(),
            body
        );
        assert_eq!(
            *ranges.lock().unwrap(),
            vec![Some(7_000)],
            "the worker resumes instead of downloading from zero"
        );

        stop.cancel();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sync_rejects_a_sha_mismatch_and_drops_the_part() {
        use bicycle_protocol::state::DiskState;

        let body: Vec<u8> = (0..5_000u32).map(|i| (i % 251) as u8).collect();
        let (addr, _, _, stop) = spawn_file_server(body.clone()).await;
        let dir = sync_temp_dir("sha");
        let store = Arc::new(StdMutex::new(
            ModelStore::open(dir.join("models"), 1 << 30).unwrap(),
        ));
        let installed = Arc::new(StdMutex::new(Vec::new()));
        let mut request = sync_request(
            "demo",
            "demo.gguf",
            &body,
            format!("http://{addr}/demo/demo.gguf"),
        );
        // The router advertises a different file.
        request.model.as_mut().unwrap().sha256 = guess_sha(b"not the body");

        let progresses = run_and_collect(
            request,
            store.clone(),
            installed.clone(),
            CancellationToken::new(),
        )
        .await;

        let last = progresses.last().unwrap();
        assert_eq!(phase(last), SyncPhase::Failed);
        assert!(last.error.contains("sha256 mismatch"), "{}", last.error);
        assert!(!dir.join("models/demo/demo.gguf").exists());
        assert!(!dir.join("models/demo/demo.gguf.part").exists());
        assert!(
            store
                .lock()
                .unwrap()
                .get("demo")
                .is_some_and(|record| record.state == DiskState::Failed)
        );
        assert!(installed.lock().unwrap().is_empty());

        stop.cancel();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sync_evicts_lru_models_when_the_quota_is_tight() {
        let first: Vec<u8> = vec![1u8; 600];
        let second: Vec<u8> = vec![2u8; 600];
        let (addr, _, _, stop) = spawn_file_server(first.clone()).await;
        let dir = sync_temp_dir("quota");
        let store = Arc::new(StdMutex::new(
            ModelStore::open(dir.join("models"), 1_000).unwrap(),
        ));
        let installed = Arc::new(StdMutex::new(Vec::new()));

        let request = sync_request(
            "first",
            "first.gguf",
            &first,
            format!("http://{addr}/first/first.gguf"),
        );
        let progresses = run_and_collect(
            request,
            store.clone(),
            installed.clone(),
            CancellationToken::new(),
        )
        .await;
        assert_eq!(phase(progresses.last().unwrap()), SyncPhase::Done);
        assert!(dir.join("models/first").exists());

        // A second model only fits after the first one is evicted.
        let (addr2, _, _, stop2) = spawn_file_server(second.clone()).await;
        let request = sync_request(
            "second",
            "second.gguf",
            &second,
            format!("http://{addr2}/second/second.gguf"),
        );
        let progresses = run_and_collect(
            request,
            store.clone(),
            installed.clone(),
            CancellationToken::new(),
        )
        .await;
        let last = progresses.last().unwrap();
        assert_eq!(phase(last), SyncPhase::Done);
        assert_eq!(last.evicted_models, vec!["first".to_owned()]);
        assert!(
            !dir.join("models/first").exists(),
            "evicted files are deleted"
        );
        assert!(dir.join("models/second").exists());
        assert_eq!(store.lock().unwrap().get("first").map(|r| r.state), None);

        stop.cancel();
        stop2.cancel();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn cancelled_sync_releases_the_store_record() {
        use bicycle_protocol::state::DiskState;

        let body = vec![7u8; 1_000];
        let (addr, _, _, stop) = spawn_file_server(body.clone()).await;
        let dir = sync_temp_dir("cancel");
        let store = Arc::new(StdMutex::new(
            ModelStore::open(dir.join("models"), 1 << 30).unwrap(),
        ));
        let installed = Arc::new(StdMutex::new(Vec::new()));
        let request = sync_request(
            "demo",
            "demo.gguf",
            &body,
            format!("http://{addr}/demo/demo.gguf"),
        );
        let cancel = CancellationToken::new();
        cancel.cancel();

        let progresses = run_and_collect(request, store.clone(), installed, cancel).await;

        let last = progresses.last().unwrap();
        assert_eq!(phase(last), SyncPhase::Failed);
        assert_eq!(last.error, "cancelled");
        assert!(
            store
                .lock()
                .unwrap()
                .get("demo")
                .is_some_and(|record| record.state == DiskState::Failed),
            "a cancelled sync must not stay Syncing"
        );

        stop.cancel();
        let _ = std::fs::remove_dir_all(dir);
    }
}
