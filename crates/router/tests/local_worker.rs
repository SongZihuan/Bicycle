//! The PC registers itself as a worker over loopback.

mod common;

use common::install_repo_model;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bicycle_router::{
    config::{LocalWorkerConfig, RepoConfig, RouterConfig},
    control::access::pairing::PairingManager,
    control::models::repo::ModelRepository,
    control::nodes::local_worker,
    control::nodes::registry::DeviceRegistry,
    control::nodes::scheduler::Scheduler,
    control::nodes::worker_link::WorkerLink,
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

#[tokio::test]
async fn pc_registers_as_a_worker() {
    let dir = temp_dir("worker");
    let repo_root = dir.join("repo");
    install_repo_model(&repo_root, MODEL);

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
