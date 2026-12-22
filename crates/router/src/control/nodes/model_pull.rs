//! Model repository listing, PC download and phone sync orchestration for
//! connected workers (`ModelWanted` / `RepoListRequest` handling).

use std::{
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use bicycle_protocol::{
    manifest::{ModelManifest, SourceKind},
    v1::{self, ModelInfo, RepoModel, RepoModels, SyncRequest, router_message},
};

use super::worker_link::{ConnectionManager, RequestKind};
use crate::control::{
    downloader::{DownloadError, DownloadManager, DownloadState},
    registry::DeviceRegistry,
    repo::ModelRepository,
};

const PC_DOWNLOAD_WAIT: Duration = Duration::from_secs(3600);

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
pub async fn handle_model_wanted(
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

#[cfg(test)]
mod tests {
    use super::repo_sources;
    use bicycle_protocol::manifest::ModelManifest;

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
}
