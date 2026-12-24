//! The PC registers itself as a worker over loopback.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bicycle_protocol::manifest::{ModelManifest, ModelSource, SourceKind};
use bicycle_router::{
    config::{LocalWorkerConfig, RepoConfig, RouterConfig},
    control::local_worker,
    control::pairing::PairingManager,
    control::registry::DeviceRegistry,
    control::repo::ModelRepository,
    control::scheduler::Scheduler,
    control::worker_link::WorkerLink,
};
use tokio::sync::Mutex as AsyncMutex;
use tokio_stream::wrappers::TcpListenerStream;

const MODEL: &str = "local-model";
const DEVICE: &str = "pc-test";

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-local-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn wait_for(mut check: impl AsyncFnMut() -> bool) {
    for _ in 0..500 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition not met within 5s");
}

fn install_repo_model(repo_root: &PathBuf) {
    let dir = repo_root.join("models").join(MODEL);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mock.gguf"), b"GGUF").unwrap();
    let manifest = ModelManifest {
        id: MODEL.into(),
        display_name: "Local Model".into(),
        family: None,
        params_b: None,
        quant: None,
        file: "mock.gguf".into(),
        size_bytes: 4,
        sha256: "0".repeat(64),
        n_ctx_max: 4096,
        n_ctx_default: None,
        chat_template: None,
        mmproj: None,
        min_ram_mb: None,
        min_free_disk_mb: None,
        llama_cpp_min_build: None,
        license: None,
        logo: None,
        sources: vec![ModelSource {
            kind: SourceKind::Local,
            url: "local".into(),
            priority: 0,
        }],
    };
    manifest.validate().unwrap();
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_string(&manifest).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn pc_registers_as_a_worker() {
    let dir = temp_dir("worker");
    let repo_root = dir.join("repo");
    install_repo_model(&repo_root);

    let pairing = Arc::new(PairingManager::load_or_create(&dir, "Test-PC").unwrap());
    let registry = Arc::new(Mutex::new(
        DeviceRegistry::load(dir.join("devices.json")).unwrap(),
    ));
    let scheduler = Arc::new(AsyncMutex::new(Scheduler::default()));
    let link = WorkerLink::new(pairing.clone(), registry.clone(), scheduler.clone());
    let connections = link.connections.clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(link.into_server())
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
            .unwrap();
    });

    let config = RouterConfig {
        data_dir: dir.clone(),
        repo: RepoConfig {
            path: repo_root.clone(),
            max_size_gb: 1,
            local_dirs: Vec::new(),
        },
        worker_port: addr.port(),
        tls: false,
        local_worker: LocalWorkerConfig {
            enabled: true,
            device_id: DEVICE.into(),
            ..LocalWorkerConfig::default()
        },
        ..RouterConfig::default()
    };
    let repo = ModelRepository::open(repo_root).unwrap();
    let task = local_worker::spawn(&config, &registry, &repo, None);

    wait_for(|| async { connections.is_online(DEVICE).await }).await;
    wait_for(|| async {
        scheduler
            .lock()
            .await
            .worker(DEVICE)
            .is_some_and(|worker| worker.can_serve(MODEL))
    })
    .await;

    // The PC got a device token in the registry, like a paired phone.
    let registry = registry.lock().unwrap();
    assert!(!registry.get(DEVICE).unwrap().token.is_empty());

    task.abort();
    std::fs::remove_dir_all(dir).unwrap();
}
