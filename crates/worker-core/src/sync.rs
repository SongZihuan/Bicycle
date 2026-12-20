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
                let _ = store.save();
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
            )
            .await;
        }
        Err(SyncFailure::Failed(message)) => {
            if let Some(model) = &request.model {
                let mut store = store.lock().expect("model store poisoned");
                store.fail_sync(&model.id);
                let _ = store.save();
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
        let _ = store.save();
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
        let _ = store.save();
        evicted
    };
    for id in &evicted {
        let _ = fs::remove_dir_all(root.join(id)).await;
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
        let _ = store.save();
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
    if request.download_url.is_empty() {
        return Err(failed("sync request without download url"));
    }
    bicycle_protocol::tls::install_crypto_provider();
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .build()
        .map_err(|err| failed(format!("http client: {err}")))?;

    let (mut hasher, mut offset) = resume_hash(part_path, checkpoint_path)
        .await
        .map_err(io_failure)?;

    let mut req = client.get(&request.download_url);
    if offset > 0 {
        req = req.header(reqwest::header::RANGE, format!("bytes={offset}-"));
    }
    if !request.download_token.is_empty() {
        req = req.bearer_auth(&request.download_token);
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
) {
    *seq += 1;
    let progress = SyncProgress {
        model_id: model_id.to_owned(),
        received_bytes: received,
        total_bytes: total,
        phase: phase as i32,
        error: error.to_owned(),
        evicted_models: evicted,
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

fn io_failure(err: std::io::Error) -> SyncFailure {
    SyncFailure::Failed(format!("io: {err}"))
}

/// Why a sync stopped.
#[derive(Debug)]
pub enum SyncFailure {
    Cancelled,
    Failed(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest as _, Sha256};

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
        assert_eq!(hex_digest(&hasher.finalize()), hex_digest(&Sha256::digest(b"hello")));

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn resume_hash_truncates_to_the_checkpoint() {
        let dir = std::env::temp_dir().join(format!("bicycle-sync-truncate-{}", std::process::id()));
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
        assert_eq!(hex_digest(&hasher.finalize()), hex_digest(&Sha256::digest(&data)));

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
}
