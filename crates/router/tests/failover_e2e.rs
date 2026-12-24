//! End-to-end failover: a request that fails before its first token is
//! re-placed on another worker.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use bicycle_protocol::manifest::{ModelManifest, ModelSource, SourceKind};
use bicycle_router::{
    config::{RepoConfig, RouterConfig},
    control::downloader::DownloadManager,
    control::pairing::PairingManager,
    control::registry::{DeviceEntry, DeviceRegistry},
    control::repo::ModelRepository,
    control::scheduler::Scheduler,
    control::worker_link::{ConnectionManager, WorkerLink},
    conversations::store::SessionStore,
    http::{AppState, build_router},
};
use bicycle_worker_core::{
    engine::MockEngine,
    session::{Session, SessionConfig},
};
use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;
use tokio_stream::wrappers::TcpListenerStream;
use tower::ServiceExt;

const MODEL: &str = "mock-model";

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-failover-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn wait_for(mut check: impl AsyncFnMut() -> bool) {
    for _ in 0..300 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition not met within 3s");
}

fn install_repo_model(repo_root: &Path) {
    let dir = repo_root.join("models").join(MODEL);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mock.gguf"), b"GGUF").unwrap();
    let manifest = ModelManifest {
        id: MODEL.into(),
        display_name: "Mock Model".into(),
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
async fn retries_on_another_worker_when_the_first_fails_before_tokens() {
    let dir = temp_dir("retry");
    let repo_root = dir.join("repo");
    install_repo_model(&repo_root);

    let pairing = Arc::new(PairingManager::load_or_create(&dir, "Test-PC").unwrap());
    // Two pre-paired workers: the pairing secret is single-use.
    let mut registry = DeviceRegistry::load(dir.join("devices.json")).unwrap();
    for (id, token) in [("phone-bad", "token-bad"), ("phone-good", "token-good")] {
        registry.upsert(DeviceEntry {
            id: id.into(),
            name: id.into(),
            fingerprint: String::new(),
            token: token.into(),
            platform: Some("android".into()),
            model: None,
            os_version: None,
            app_version: None,
            default_model: None,
            last_addr: None,
            last_seen: None,
            name_locked: false,
        });
    }
    registry.save().unwrap();
    let registry = Arc::new(std::sync::Mutex::new(registry));

    let scheduler = Arc::new(AsyncMutex::new(Scheduler::default()));
    let link = WorkerLink::new(pairing.clone(), registry.clone(), scheduler.clone());
    let connections: ConnectionManager = link.connections.clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(link.into_server())
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
            .unwrap();
    });

    // "phone-bad" sorts first in the pool, so it is tried first.
    let mut bad_config = SessionConfig::new(
        format!("http://{addr}"),
        "phone-bad",
        "token-bad",
        "Bad Phone",
    );
    bad_config.installed_models = vec![MODEL.into()];
    let bad_worker = tokio::spawn(
        Session::new(bad_config, Box::new(MockEngine::default().failing("boom"))).run(),
    );

    let mut good_config = SessionConfig::new(
        format!("http://{addr}"),
        "phone-good",
        "token-good",
        "Good Phone",
    );
    good_config.installed_models = vec![MODEL.into()];
    let good_worker =
        tokio::spawn(Session::new(good_config, Box::new(MockEngine::default())).run());

    wait_for(|| async {
        let scheduler = scheduler.lock().await;
        scheduler
            .worker("phone-bad")
            .is_some_and(|w| w.can_serve(MODEL))
            && scheduler
                .worker("phone-good")
                .is_some_and(|w| w.can_serve(MODEL))
    })
    .await;

    let config = RouterConfig {
        data_dir: dir.clone(),
        repo: RepoConfig {
            path: repo_root,
            max_size_gb: 1,
            local_dirs: Vec::new(),
        },
        ..RouterConfig::default()
    };
    let repo = Arc::new(ModelRepository::open(dir.join("repo")).unwrap());
    let downloads = DownloadManager::new(repo.clone(), 1).unwrap();
    let app = build_router(AppState {
        config: Arc::new(config),
        repo,
        registry,
        workers: connections.clone(),
        scheduler,
        pairing,
        sessions: Arc::new(SessionStore::open_in_memory().await.unwrap()),
        kb: std::sync::Arc::new(bicycle_router::kb::KbStore::open_in_memory().await.unwrap()),
        mcp: std::sync::Arc::new(bicycle_router::agent::mcp::McpManager::default()),
        audit: std::sync::Arc::new(
            bicycle_router::agent::audit::AuditLog::open_in_memory()
                .await
                .unwrap(),
        ),
        runtimes: Default::default(),
        api_keys: Arc::new(bicycle_router::control::api_keys::ApiKeyStore::in_memory()),
        downloads,
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "model": MODEL,
                        "messages": [{ "role": "user", "content": "hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["choices"][0]["message"]["content"], "Hello from mock!");

    bad_worker.abort();
    good_worker.abort();
    std::fs::remove_dir_all(dir).unwrap();
}
