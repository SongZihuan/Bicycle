//! The PC as a worker: an in-process session over loopback.
//!
//! Reuses the real worker protocol (gRPC session + runner + [`LlamaEngine`])
//! instead of a second code path, so a desktop-only setup behaves exactly like
//! a phone that happens to run on the same machine. Models are read from the
//! router repository; nothing is copied or synced.
//!
//! [`spawn_embedding_node`] runs a dedicated **embedding-only** worker for the
//! knowledge base: it advertises only downloaded embedding models, so chat
//! sessions never get placed on it and its loaded embedding model is not
//! evicted by chat traffic.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use bicycle_protocol::manifest::ModelType;
use bicycle_worker_core::session::{Session, SessionConfig};
use bicycle_worker_llama::LlamaEngine;

use bicycle_protocol::time::now_unix;

use crate::{
    config::RouterConfig,
    control::access::pairing::{TOKEN_BYTES, random_hex},
    control::models::{
        downloader::DownloadManager,
        repo::{MODELS_DIR, ModelRepository},
    },
    control::nodes::registry::{DeviceEntry, DeviceRegistry},
};
/// Spawn the local worker session. It reconnects until the process exits.
pub fn spawn(
    config: &RouterConfig,
    registry: &Arc<Mutex<DeviceRegistry>>,
    repo: &ModelRepository,
    tls_fingerprint: Option<String>,
) -> tokio::task::JoinHandle<()> {
    let device_id = config.local_worker.device_id.clone();
    let name = if config.local_worker.name.is_empty() {
        format!("{} (PC)", config.router_name)
    } else {
        config.local_worker.name.clone()
    };
    let endpoint = format!("http://127.0.0.1:{}", config.worker_port);
    let models_dir = config.repo.path.join(MODELS_DIR);

    // Same machine: mint (or reuse) a device token instead of scanning a QR.
    let token = {
        let mut registry = registry.lock().expect("device registry poisoned");
        let token = registry
            .get(&device_id)
            .map(|entry| entry.token.clone())
            .unwrap_or_else(|| random_hex(TOKEN_BYTES));
        registry.upsert(DeviceEntry {
            id: device_id.clone(),
            name: name.clone(),
            fingerprint: String::new(),
            token: token.clone(),
            platform: Some("pc".into()),
            model: None,
            os_version: None,
            app_version: None,
            default_model: None,
            last_addr: Some(format!("127.0.0.1:{}", config.worker_port)),
            last_seen: Some(now_unix().to_string()),
            name_locked: false,
        });
        if let Err(err) = registry.save() {
            tracing::warn!(%err, "failed to save the local device");
        }
        token
    };

    // The scheduler only routes to models whose file is really present.
    let installed: Vec<String> = repo
        .list()
        .into_iter()
        .filter(|manifest| repo.is_downloaded(manifest))
        .map(|manifest| manifest.id)
        .collect();

    let mut session_config = SessionConfig::new(endpoint, device_id.clone(), token, name);
    session_config.tls_fingerprint = tls_fingerprint;
    session_config.installed_models = installed;
    // Models already live in the repository: disable the phone-style copy.
    session_config.model_dir = PathBuf::new();
    session_config.backend = pc_backend(config.local_worker.n_gpu_layers);
    session_config.quota_bytes = config.local_worker.quota_gb << 30;
    session_config.reconnect = true;

    let engine = LlamaEngine::new(models_dir).with_gpu_layers(config.local_worker.n_gpu_layers);
    let session = Session::new(session_config, Box::new(engine));
    tokio::spawn(async move {
        if let Err(err) = session.run().await {
            tracing::warn!(%err, device = %device_id, "local worker session ended");
        }
    })
}

/// Backend label advertised by a PC worker. With `n_gpu_layers != 0` (default
/// `-1` = auto all layers) on a Metal-enabled Mac build this is `Metal`, so the
/// console scheduler and UI show the GPU backend actually being used rather
/// than `Cpu`.
pub fn pc_backend(n_gpu_layers: i32) -> bicycle_protocol::v1::Backend {
    use bicycle_protocol::v1::Backend;
    if n_gpu_layers == 0 || !LlamaEngine::gpu_offload_supported() {
        return Backend::Cpu;
    }
    if cfg!(target_os = "macos") {
        Backend::Metal
    } else {
        Backend::Vulkan
    }
}

/// Downloaded embedding model ids in the PC repository (what the local
/// embedding worker is allowed to serve).
pub fn downloaded_embedding_ids(repo: &ModelRepository) -> Vec<String> {
    repo.list_by_type(ModelType::Embedding)
        .into_iter()
        .filter(|manifest| repo.is_downloaded(manifest))
        .map(|manifest| manifest.id)
        .collect()
}

/// Spawn the dedicated PC embedding worker and keep its advertised model list
/// in sync with the repository on disk.
///
/// Unlike a phone worker (which downloads models from the PC into its own
/// store), this session reads GGUF files straight from `repo` (`model_dir` is
/// empty, disabling phone-style sync). Download completion is picked up within
/// ~2s via [`InstalledModelsHandle`], which pushes a fresh status frame so the
/// router scheduler immediately knows the worker can serve the new model.
pub fn spawn_embedding_node(
    config: &RouterConfig,
    registry: &Arc<Mutex<DeviceRegistry>>,
    repo: Arc<ModelRepository>,
    downloads: DownloadManager,
    tls_fingerprint: Option<String>,
) -> tokio::task::JoinHandle<()> {
    let device_id = config.local_worker.device_id.clone();
    let base_name = if config.local_worker.name.is_empty() {
        format!("{} (PC)", config.router_name)
    } else {
        config.local_worker.name.clone()
    };
    let name = format!("{base_name} Embedding");
    let endpoint = format!("http://127.0.0.1:{}", config.worker_port);
    let models_dir = config.repo.path.join(MODELS_DIR);
    let default_model = config.kb.embedding_model.clone();
    let auto_download = config.kb.auto_download_embedding_model;
    let local_enabled = config.local_worker.enabled && config.kb.local_embedding;

    let token = {
        let mut registry = registry.lock().expect("device registry poisoned");
        let token = registry
            .get(&device_id)
            .map(|entry| entry.token.clone())
            .unwrap_or_else(|| random_hex(TOKEN_BYTES));
        registry.upsert(DeviceEntry {
            id: device_id.clone(),
            name: name.clone(),
            fingerprint: String::new(),
            token: token.clone(),
            platform: Some("pc".into()),
            model: None,
            os_version: None,
            app_version: None,
            default_model: Some(default_model.clone()),
            last_addr: Some(format!("127.0.0.1:{}", config.worker_port)),
            last_seen: Some(now_unix().to_string()),
            name_locked: false,
        });
        if let Err(err) = registry.save() {
            tracing::warn!(%err, "failed to save the local embedding device");
        }
        token
    };

    let mut session_config = SessionConfig::new(endpoint, device_id.clone(), token, name);
    session_config.tls_fingerprint = tls_fingerprint;
    session_config.installed_models = downloaded_embedding_ids(&repo);
    session_config.default_model = default_model.clone();
    session_config.model_dir = PathBuf::new();
    session_config.backend = pc_backend(config.local_worker.n_gpu_layers);
    session_config.quota_bytes = config.local_worker.quota_gb << 30;
    session_config.reconnect = true;

    let engine = LlamaEngine::new(models_dir)
        .with_gpu_layers(config.local_worker.n_gpu_layers)
        .with_embedding_only(true);
    let session = Session::new(session_config, Box::new(engine));
    let installed_handle = session.installed_models_handle();

    // Single task owns both `session` and the maintenance ticker so cancelling
    // the returned JoinHandle drops `Session` (and its last `RunnerHandle`)
    // deterministically, letting the engine thread unload llama.cpp cleanly.
    tokio::spawn(async move {
        let maintenance = async move {
            // Retry a failed background download at most every 5 minutes.
            let mut last_download_attempt = Instant::now() - Duration::from_secs(301);
            let mut ticker = tokio::time::interval(Duration::from_secs(2));
            loop {
                ticker.tick().await;
                installed_handle.set(downloaded_embedding_ids(&repo));
                if !local_enabled || !auto_download {
                    continue;
                }
                let configured = default_model.trim();
                if configured.is_empty() {
                    continue;
                }
                let Some(manifest) = repo.get(configured).filter(|m| m.is_embedding()) else {
                    continue;
                };
                if repo.is_downloaded(&manifest) || downloads.is_active(&manifest.id) {
                    continue;
                }
                if last_download_attempt.elapsed() < Duration::from_secs(300) {
                    continue;
                }
                last_download_attempt = Instant::now();
                match downloads.start(manifest) {
                    Ok(_) => tracing::info!(
                        model = %configured,
                        "started background download of default KB embedding model"
                    ),
                    Err(err) => tracing::warn!(
                        model = %configured,
                        %err,
                        "could not start default embedding model download"
                    ),
                }
            }
        };
        tokio::select! {
            result = session.run() => {
                if let Err(err) = result {
                    tracing::warn!(%err, device = %device_id, "local embedding session ended");
                }
            }
            _ = maintenance => {}
        }
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn pc_backend_matches_gpu_layers_setting() {
        use bicycle_protocol::v1::Backend;
        assert_eq!(super::pc_backend(0), Backend::Cpu);
        if super::pc_backend(-1) != Backend::Cpu {
            // GPU backend compiled in: macOS reports Metal for both auto and
            // explicit layer counts.
            assert_eq!(super::pc_backend(99), super::pc_backend(-1));
            if cfg!(target_os = "macos") {
                assert_eq!(super::pc_backend(-1), Backend::Metal);
            }
        }
    }
}
