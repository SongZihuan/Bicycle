//! Sync + switch over a real loopback worker session: the phone pulls a model
//! from the router file server, verifies and installs it, then switches to it.
//! Exercises `/control/workers/{id}/sync` (SSE) and `/control/workers/{id}/switch`.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use bicycle_protocol::v1::{ModelWanted, RepoListRequest, WorkerMessage, worker_message};
use bicycle_router::{
    config::{RepoConfig, RouterConfig},
    control::downloader::DownloadManager,
    control::pairing::PairingManager,
    control::registry::DeviceRegistry,
    control::repo::ModelRepository,
    control::scheduler::Scheduler,
    control::worker_link::{ModelPull, WorkerLink},
    conversations::store::SessionStore,
    http::{AppState, build_router},
};
use bicycle_worker_core::{
    engine::MockEngine,
    session::{Session, SessionConfig},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AsyncMutex;
use tokio_stream::wrappers::TcpListenerStream;
use tower::ServiceExt as _;

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-sync-{name}-{}-{nanos}",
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

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Write a model file plus a matching manifest into the router repository.
fn write_model(root: &std::path::Path, id: &str, bytes: &[u8]) {
    let dir = root.join("models").join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let manifest = json!({
        "id": id,
        "display_name": "Mock Model",
        "family": "mock",
        "quant": "Q4_K_M",
        "file": "mock.gguf",
        "size_bytes": bytes.len(),
        "sha256": sha256_hex(bytes),
        "n_ctx_max": 4096,
        "n_ctx_default": 2048,
        "sources": [{ "kind": "local", "url": "unused.gguf" }]
    });
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
    std::fs::write(dir.join("mock.gguf"), bytes).unwrap();
}

/// Write only a manifest (with a local source): the GGUF still has to be
/// downloaded into the repository.
fn write_pending_model(root: &std::path::Path, id: &str, bytes: &[u8], source: &std::path::Path) {
    let dir = root.join("models").join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let manifest = json!({
        "id": id,
        "display_name": "Pulled Model",
        "family": "mock",
        "quant": "Q4_K_M",
        "file": "pulled.gguf",
        "size_bytes": bytes.len(),
        "sha256": sha256_hex(bytes),
        "n_ctx_max": 4096,
        "n_ctx_default": 2048,
        "sources": [{
            "kind": "local",
            "url": source.display().to_string(),
            "priority": 0
        }]
    });
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

async fn post_json(app: &Router, uri: &str, token: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn post_sse(app: &Router, uri: &str, token: &str, body: Value) -> (StatusCode, String) {
    let request = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = tokio::time::timeout(
        Duration::from_secs(60),
        axum::body::to_bytes(response.into_body(), usize::MAX),
    )
    .await
    .expect("sync stream should finish")
    .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn sync_then_switch_over_the_control_api() {
    let dir = temp_dir("chain");

    // The router app must be reachable over TCP: the phone downloads from it.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = listener.local_addr().unwrap();

    let config = RouterConfig {
        bind: "127.0.0.1".into(),
        port: http_addr.port(),
        data_dir: dir.clone(),
        repo: RepoConfig {
            path: dir.join("repo"),
            max_size_gb: 10,
            local_dirs: Vec::new(),
        },
        // Forces the file server to check the device token.
        auth_token: Some("router-token".into()),
        ..RouterConfig::default()
    };
    let bytes: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    write_model(&config.repo.path, "mock-model", &bytes);

    let pairing = Arc::new(PairingManager::load_or_create(&dir, "Test-PC").unwrap());
    let control_token = pairing.identity().token.clone();
    let pairing_secret = pairing.pairing_secret().0;

    let registry = Arc::new(Mutex::new(
        DeviceRegistry::load(dir.join("devices.json")).unwrap(),
    ));
    let scheduler = Arc::new(AsyncMutex::new(Scheduler::default()));
    let link = WorkerLink::new(pairing.clone(), registry.clone(), scheduler.clone());
    let connections = link.connections.clone();

    let worker_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let worker_addr = worker_listener.local_addr().unwrap();
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(link.into_server())
            .serve_with_incoming(TcpListenerStream::new(worker_listener))
            .await
            .unwrap();
    });

    let repo = Arc::new(ModelRepository::open(config.repo.path.clone()).unwrap());
    let downloads = DownloadManager::new(repo.clone(), config.repo.max_size_gb).unwrap();
    let app = build_router(AppState {
        config: Arc::new(config),
        repo,
        registry: registry.clone(),
        workers: connections.clone(),
        scheduler,
        pairing,
        api_keys: Arc::new(bicycle_router::control::api_keys::ApiKeyStore::in_memory()),
        sessions: Arc::new(SessionStore::open_in_memory().await.unwrap()),
        kb: std::sync::Arc::new(bicycle_router::kb::KbStore::open_in_memory().await.unwrap()),
        mcp: std::sync::Arc::new(bicycle_router::agent::mcp::McpManager::default()),
        audit: std::sync::Arc::new(
            bicycle_router::agent::audit::AuditLog::open_in_memory()
                .await
                .unwrap(),
        ),
        runtimes: Default::default(),
        downloads,
    });
    // The served app and the in-process test handle share the same state.
    let calls = app.clone();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    // Phone session with a real model store.
    let phone_dir = dir.join("phone-models");
    let mut session_config =
        SessionConfig::new(format!("http://{worker_addr}"), "phone-1", "", "Pixel");
    session_config.pairing_secret = pairing_secret;
    session_config.model_dir = phone_dir.clone();
    session_config.quota_bytes = 1 << 30;
    let worker = tokio::spawn(Session::new(session_config, Box::new(MockEngine::default())).run());
    wait_for(|| async { connections.is_online("phone-1").await }).await;
    // The device token is issued during Hello; sync needs it for the file server.
    wait_for(|| async { registry.lock().unwrap().get("phone-1").is_some() }).await;

    // The phone reads the repository as JSON over the same file-server auth
    // and can download from it.
    let device_token = registry
        .lock()
        .unwrap()
        .get("phone-1")
        .unwrap()
        .token
        .clone();
    let client = reqwest::Client::new();
    let unauthorized = client
        .get(format!("http://{http_addr}/models"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), reqwest::StatusCode::UNAUTHORIZED);
    let listing: Value = client
        .get(format!("http://{http_addr}/models"))
        .bearer_auth(&device_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let entry = listing["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["id"] == "mock-model")
        .unwrap();
    assert_eq!(entry["downloaded"], true);
    assert_eq!(entry["download_path"], "/models/mock-model/mock.gguf");
    assert_eq!(entry["size_bytes"], bytes.len());

    // Pull the model: the SSE stream must end with a done terminal.
    let (status, stream) = post_sse(
        &calls,
        "/control/workers/phone-1/sync",
        &control_token,
        json!({ "model_id": "mock-model" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{stream}");
    assert!(
        stream.contains("\"phase\":\"done\""),
        "sync stream: {stream}"
    );
    assert!(
        stream.contains("\"received_bytes\":200000"),
        "sync stream: {stream}"
    );

    // The phone has the verified file.
    assert_eq!(
        std::fs::read(phone_dir.join("mock-model").join("mock.gguf")).unwrap(),
        bytes
    );

    // The router learned about the new model through DeviceStatus.
    wait_for(|| async {
        connections
            .status("phone-1")
            .await
            .is_some_and(|status| status.installed_models.iter().any(|id| id == "mock-model"))
    })
    .await;

    // Switch the phone to the synced model.
    let (status, outcome) = post_json(
        &calls,
        "/control/workers/phone-1/switch",
        &control_token,
        json!({ "model_id": "mock-model", "on_busy": "drain" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{outcome}");
    assert_eq!(outcome["state"], "ready", "{outcome}");
    assert_eq!(outcome["phase"], "ready", "{outcome}");

    // Unload, then delete the synced model from the phone.
    let (status, outcome) = post_json(
        &calls,
        "/control/workers/phone-1/unload",
        &control_token,
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{outcome}");
    assert_eq!(outcome["state"], "unloaded", "{outcome}");

    let (status, outcome) = post_json(
        &calls,
        "/control/workers/phone-1/delete-model",
        &control_token,
        json!({ "model_id": "mock-model" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{outcome}");
    assert_eq!(outcome["state"], "deleted", "{outcome}");
    assert!(!phone_dir.join("mock-model").exists());
    wait_for(|| async {
        connections
            .status("phone-1")
            .await
            .is_some_and(|status| status.installed_models.is_empty())
    })
    .await;

    // Syncing an unknown model is a 404 before touching the worker.
    let (status, _) = post_sse(
        &calls,
        "/control/workers/phone-1/sync",
        &control_token,
        json!({ "model_id": "nope" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    worker.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

/// The phone browses the PC repository and pulls a model by itself: the
/// router downloads the GGUF first, then pushes a `SyncRequest`.
#[tokio::test]
async fn phone_lists_repo_and_pulls_a_model() {
    let dir = temp_dir("phone-pull");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = listener.local_addr().unwrap();
    let config = RouterConfig {
        bind: "127.0.0.1".into(),
        port: http_addr.port(),
        data_dir: dir.clone(),
        repo: RepoConfig {
            path: dir.join("repo"),
            max_size_gb: 10,
            local_dirs: Vec::new(),
        },
        ..RouterConfig::default()
    };
    let bytes: Vec<u8> = (0..150_000u32).map(|i| (i % 251) as u8).collect();
    let source = dir.join("source.gguf");
    std::fs::write(&source, &bytes).unwrap();
    write_pending_model(&config.repo.path, "pulled-model", &bytes, &source);

    let pairing = Arc::new(PairingManager::load_or_create(&dir, "Test-PC").unwrap());
    let pairing_secret = pairing.pairing_secret().0;
    let registry = Arc::new(Mutex::new(
        DeviceRegistry::load(dir.join("devices.json")).unwrap(),
    ));
    let scheduler = Arc::new(AsyncMutex::new(Scheduler::default()));
    let repo = Arc::new(ModelRepository::open(config.repo.path.clone()).unwrap());
    let downloads = DownloadManager::new(repo.clone(), config.repo.max_size_gb).unwrap();
    let link = WorkerLink::new(pairing.clone(), registry.clone(), scheduler.clone())
        .with_model_pull(ModelPull {
            repo: repo.clone(),
            downloads: downloads.clone(),
            advertise_host: "127.0.0.1".into(),
            port: config.port,
        });
    let connections = link.connections.clone();

    let worker_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let worker_addr = worker_listener.local_addr().unwrap();
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(link.into_server())
            .serve_with_incoming(TcpListenerStream::new(worker_listener))
            .await
            .unwrap();
    });

    let app = build_router(AppState {
        config: Arc::new(config),
        repo,
        registry: registry.clone(),
        workers: connections.clone(),
        scheduler,
        pairing,
        api_keys: Arc::new(bicycle_router::control::api_keys::ApiKeyStore::in_memory()),
        sessions: Arc::new(SessionStore::open_in_memory().await.unwrap()),
        kb: std::sync::Arc::new(bicycle_router::kb::KbStore::open_in_memory().await.unwrap()),
        mcp: std::sync::Arc::new(bicycle_router::agent::mcp::McpManager::default()),
        audit: std::sync::Arc::new(
            bicycle_router::agent::audit::AuditLog::open_in_memory()
                .await
                .unwrap(),
        ),
        runtimes: Default::default(),
        downloads,
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let phone_dir = dir.join("phone-models");
    let mut session_config =
        SessionConfig::new(format!("http://{worker_addr}"), "phone-1", "", "Pixel");
    session_config.pairing_secret = pairing_secret;
    session_config.model_dir = phone_dir.clone();
    session_config.quota_bytes = 1 << 30;
    let session = Session::new(session_config, Box::new(MockEngine::default()));
    let commands = session.command_sender();
    let repo_state = session.repo_models_state();
    let worker = tokio::spawn(session.run());
    wait_for(|| async { connections.is_online("phone-1").await }).await;
    wait_for(|| async { registry.lock().unwrap().get("phone-1").is_some() }).await;

    // Browse: the model is listed but not downloaded on the PC yet.
    commands
        .send(WorkerMessage::session(
            worker_message::Body::RepoListRequest(RepoListRequest {}),
        ))
        .await
        .unwrap();
    wait_for(|| async {
        repo_state.get().is_some_and(|repo| {
            repo.models
                .iter()
                .any(|model| model.id == "pulled-model" && !model.downloaded)
        })
    })
    .await;

    // Manual pull: router-side download, then sync to the phone.
    commands
        .send(WorkerMessage::session(worker_message::Body::ModelWanted(
            ModelWanted {
                model_id: "pulled-model".into(),
            },
        )))
        .await
        .unwrap();
    wait_for(|| async { phone_dir.join("pulled-model").join("pulled.gguf").is_file() }).await;
    assert_eq!(
        std::fs::read(phone_dir.join("pulled-model").join("pulled.gguf")).unwrap(),
        bytes
    );

    worker.abort();
    std::fs::remove_dir_all(dir).unwrap();
}
