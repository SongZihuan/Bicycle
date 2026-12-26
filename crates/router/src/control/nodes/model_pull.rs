//! Model repository listing, PC download and phone sync orchestration for
//! connected workers (`ModelWanted` / `RepoListRequest` handling).

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use bicycle_protocol::{
    manifest::{ModelManifest, SourceKind},
    v1::{
        self, ModelInfo, RepoModel, RepoModels, SyncPhase, SyncRequest, router_message,
        worker_message,
    },
};

use super::worker_link::{ConnectionManager, RequestKind};
use crate::control::{
    models::downloader::{DownloadError, DownloadManager, DownloadState},
    models::repo::ModelRepository,
    nodes::registry::DeviceRegistry,
};

const PC_DOWNLOAD_WAIT: Duration = Duration::from_secs(3600);
/// Interval between repository refreshes while the PC download runs, so the
/// phone sees live PC byte progress instead of a stale "downloading" badge.
const REPO_PROGRESS_INTERVAL: Duration = Duration::from_secs(2);

// ============================================================================

/// Background pull state shared by clones of [`ModelPull`].
#[derive(Debug, Default, Clone)]
pub struct ModelPullQueue {
    /// `(device_id, model_id)` pairs with a waiter task already in flight.
    inflight: Arc<StdMutex<HashSet<(String, String)>>>,
    /// Per-device FIFO for phone transfers: concurrent PC downloads may finish
    /// together, but only one `SyncRequest` runs on a phone at a time.
    device_locks: Arc<StdMutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

impl ModelPullQueue {
    fn try_acquire(&self, device_id: &str, model_id: &str) -> Option<WantedGuard> {
        let key = (device_id.to_owned(), model_id.to_owned());
        let inserted = self
            .inflight
            .lock()
            .expect("model pull inflight poisoned")
            .insert(key.clone());
        inserted.then(|| WantedGuard {
            inflight: self.inflight.clone(),
            key,
        })
    }

    fn device_lock(&self, device_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.device_locks
            .lock()
            .expect("model pull locks poisoned")
            .entry(device_id.to_owned())
            .or_default()
            .clone()
    }
}

struct WantedGuard {
    inflight: Arc<StdMutex<HashSet<(String, String)>>>,
    key: (String, String),
}

impl Drop for WantedGuard {
    fn drop(&mut self) {
        self.inflight
            .lock()
            .expect("model pull inflight poisoned")
            .remove(&self.key);
    }
}

/// Router-side repository access for `ModelWanted` / `RepoListRequest`.
#[derive(Debug, Clone)]
pub struct ModelPull {
    pub repo: Arc<ModelRepository>,
    pub downloads: DownloadManager,
    /// Host to fall back to when the requesting device's address is unknown.
    pub advertise_host: String,
    /// Port of the router HTTP server (the model file server).
    pub port: u16,
    pub queue: ModelPullQueue,
}

impl ModelPull {
    /// Base URL of the file server as seen from `peer`.
    fn base_url_for(&self, peer: Option<SocketAddr>) -> String {
        file_server_base_url(&self.advertise_host, self.port, peer)
    }
}

/// File-server base URL reachable from a device at `peer`.
///
/// The local address of the interface that routes to the device wins over the
/// configured fallback host (so a phone gets the Wi-Fi address, not a WSL/VPN
/// adapter or `127.0.0.1`).
pub fn file_server_base_url(advertise_host: &str, port: u16, peer: Option<SocketAddr>) -> String {
    let host = peer
        .and_then(local_ip_towards)
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| advertise_host.to_owned());
    format!("http://{host}:{port}")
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
pub async fn send_repo_models(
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
                download_error: job
                    .as_ref()
                    .and_then(|job| job.error.clone())
                    .unwrap_or_default(),
                sources: repo_sources(&manifest),
                file: manifest.file.clone(),
                sha256: manifest.sha256.clone(),
                pc_received_bytes: job.as_ref().map(|job| job.received_bytes).unwrap_or(0),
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
///
/// Runs in a background task so the worker session read loop stays free for
/// heartbeats, status frames and the transfer's own `SyncProgress` frames.
/// Duplicate `ModelWanted` requests for the same device and model coalesce.
pub async fn handle_model_wanted(
    connections: &ConnectionManager,
    device_id: &str,
    model_id: &str,
    pull: ModelPull,
    registry: Arc<StdMutex<DeviceRegistry>>,
) {
    let Some(manifest) = pull.repo.get(model_id) else {
        tracing::warn!(%device_id, model = %model_id, "phone requested an unknown model");
        send_repo_models(
            connections,
            device_id,
            &pull,
            &format!("model {model_id:?} not found"),
        )
        .await;
        return;
    };

    let Some(guard) = pull.queue.try_acquire(device_id, model_id) else {
        tracing::debug!(%device_id, model = %model_id, "model pull already in flight");
        send_repo_models(connections, device_id, &pull, "").await;
        return;
    };

    tracing::info!(
        %device_id,
        model = %manifest.id,
        downloaded_on_pc = pull.repo.is_downloaded(&manifest),
        "handling ModelWanted"
    );
    let connections = connections.clone();
    let device_id = device_id.to_owned();
    tokio::spawn(async move {
        let _guard = guard;
        run_model_wanted(&connections, &device_id, manifest, &pull, &registry).await;
    });
}

async fn run_model_wanted(
    connections: &ConnectionManager,
    device_id: &str,
    manifest: ModelManifest,
    pull: &ModelPull,
    registry: &Arc<StdMutex<DeviceRegistry>>,
) {
    if !pull.repo.is_downloaded(&manifest) {
        if !pull.downloads.is_active(&manifest.id)
            && let Err(err) = pull.downloads.start(manifest.clone())
        {
            match err {
                DownloadError::AlreadyActive(_) => {}
                DownloadError::AlreadyPresent(_) if pull.repo.is_downloaded(&manifest) => {}
                _ => {
                    send_repo_models(connections, device_id, pull, &err.to_string()).await;
                    return;
                }
            }
        }
        send_repo_models(connections, device_id, pull, "").await;

        let deadline = Instant::now() + PC_DOWNLOAD_WAIT;
        let mut last_repo_push = Instant::now();
        loop {
            if pull.repo.is_downloaded(&manifest) {
                break;
            }
            let job = pull.downloads.get(&manifest.id);
            match job.as_ref().map(|job| job.state) {
                Some(DownloadState::Failed | DownloadState::Cancelled) => {
                    let detail = job
                        .and_then(|job| job.error)
                        .filter(|err| !err.is_empty())
                        .unwrap_or_else(|| "未知错误".to_owned());
                    let message = format!("电脑端下载失败：{detail}");
                    tracing::warn!(%device_id, model = %manifest.id, %message, "ModelWanted aborted");
                    send_repo_models(connections, device_id, pull, &message).await;
                    return;
                }
                Some(DownloadState::Done) => {
                    let message = format!(
                        "电脑端下载已结束，但模型文件未就绪：{}",
                        manifest.id
                    );
                    tracing::warn!(%device_id, model = %manifest.id, %message, "ModelWanted aborted: download finished but file missing");
                    send_repo_models(connections, device_id, pull, &message).await;
                    return;
                }
                Some(DownloadState::Queued | DownloadState::Downloading | DownloadState::Verifying) => {}
                None => {
                    let message = format!(
                        "电脑端下载任务已丢失，无法继续同步：{}",
                        manifest.id
                    );
                    tracing::warn!(%device_id, model = %manifest.id, "ModelWanted aborted: download record missing");
                    send_repo_models(connections, device_id, pull, &message).await;
                    return;
                }
            }
            if Instant::now() >= deadline {
                let message = format!("timed out waiting for the PC download of {}", manifest.id);
                tracing::warn!(%device_id, model = %manifest.id, "ModelWanted timed out");
                send_repo_models(connections, device_id, pull, &message).await;
                return;
            }
            if last_repo_push.elapsed() >= REPO_PROGRESS_INTERVAL {
                send_repo_models(connections, device_id, pull, "").await;
                last_repo_push = Instant::now();
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        send_repo_models(connections, device_id, pull, "").await;
    }

    // Serialize phone transfers per device so concurrent PC download finishes
    // do not collide on the worker's single sync slot.
    let lock = pull.queue.device_lock(device_id);
    let _permit = lock.lock().await;
    let error = match push_sync(connections, device_id, &manifest, pull, registry).await {
        Ok(()) => String::new(),
        Err(err) => err,
    };
    drop(_permit);
    send_repo_models(connections, device_id, pull, &error).await;
}

/// Send one `SyncRequest` to the worker and drain its progress frames until a
/// terminal frame, reporting the outcome.
async fn push_sync(
    connections: &ConnectionManager,
    device_id: &str,
    manifest: &ModelManifest,
    pull: &ModelPull,
    registry: &StdMutex<DeviceRegistry>,
) -> Result<(), String> {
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
        return Err(format!("device {device_id:?} is not paired"));
    };

    let download_url = format!(
        "{}/models/{}/{}",
        pull.base_url_for(peer),
        manifest.id,
        manifest.file
    );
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
        download_url: download_url.clone(),
        download_token: token,
        mirror_urls: crate::control::models::repo::mirror_urls(manifest),
    };

    tracing::info!(
        %device_id,
        model = %manifest.id,
        url = %download_url,
        "pushing SyncRequest to worker"
    );
    let mut generation = connections
        .dispatch(
            device_id,
            RequestKind::Sync,
            router_message::Body::Sync(request),
        )
        .await
        .map_err(|err| err.to_string())?;

    while let Some(frame) = generation.next().await {
        match frame.body {
            Some(worker_message::Body::SyncProgress(progress)) => {
                match SyncPhase::try_from(progress.phase) {
                    Ok(SyncPhase::Done) => {
                        tracing::info!(
                            %device_id,
                            model = %progress.model_id,
                            bytes = progress.received_bytes,
                            url = %progress.url,
                            "model sync completed on device"
                        );
                        return Ok(());
                    }
                    Ok(SyncPhase::Failed) => {
                        let message = if progress.error.is_empty() {
                            format!("model {} sync failed on device", progress.model_id)
                        } else {
                            progress.error
                        };
                        tracing::warn!(
                            %device_id,
                            model = %progress.model_id,
                            error = %message,
                            "model sync failed on device"
                        );
                        return Err(message);
                    }
                    _ => continue,
                }
            }
            Some(worker_message::Body::Error(err)) => {
                tracing::warn!(
                    %device_id,
                    model = %manifest.id,
                    code = ?err.code(),
                    error = %err.message,
                    "sync request returned a worker error"
                );
                return Err(err.message);
            }
            _ => continue,
        }
    }
    Err(format!(
        "worker connection ended before model {} sync completed",
        manifest.id
    ))
}

#[cfg(test)]
mod tests {
    use super::{ModelPullQueue, file_server_base_url, repo_sources};
    use bicycle_protocol::manifest::ModelManifest;
    use std::net::SocketAddr;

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
    fn pull_queue_coalesces_per_device_and_model_and_releases_on_drop() {
        let queue = ModelPullQueue::default();
        let first = queue.try_acquire("dev1", "m1").expect("first acquires");
        assert!(queue.try_acquire("dev1", "m1").is_none());
        // Different model or different device is independent.
        let other_model = queue.try_acquire("dev1", "m2").expect("other model");
        let other_device = queue.try_acquire("dev2", "m1").expect("other device");
        drop(first);
        assert!(queue.try_acquire("dev1", "m1").is_some());
        drop((other_model, other_device));
    }

    #[test]
    fn pull_queue_serializes_phone_transfers_per_device() {
        let queue = ModelPullQueue::default();
        let clone = queue.clone();
        assert!(std::sync::Arc::ptr_eq(
            &queue.device_lock("dev1"),
            &clone.device_lock("dev1")
        ));
        assert!(!std::sync::Arc::ptr_eq(
            &queue.device_lock("dev1"),
            &queue.device_lock("dev2")
        ));
    }

    #[test]
    fn file_server_base_url_picks_interface_towards_peer_or_falls_back() {
        assert_eq!(
            file_server_base_url("192.0.2.10", 8443, None),
            "http://192.0.2.10:8443"
        );
        // 127.0.0.1 peer routes over loopback -> 127.0.0.1 local address.
        let peer: SocketAddr = "127.0.0.1:54321".parse().unwrap();
        assert_eq!(
            file_server_base_url("192.0.2.10", 8443, Some(peer)),
            "http://127.0.0.1:8443"
        );
    }
}
