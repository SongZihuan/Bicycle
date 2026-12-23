//! The PC as a worker: an in-process session over loopback.
//!
//! Reuses the real worker protocol (gRPC session + runner + [`LlamaEngine`])
//! instead of a second code path, so a desktop-only setup behaves exactly like
//! a phone that happens to run on the same machine. Models are read from the
//! router repository; nothing is copied or synced.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use bicycle_worker_core::session::{Session, SessionConfig};
use bicycle_worker_llama::LlamaEngine;

use bicycle_protocol::time::now_unix;

use crate::{
    config::RouterConfig,
    control::access::pairing::{TOKEN_BYTES, random_hex},
    control::models::repo::{MODELS_DIR, ModelRepository},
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
