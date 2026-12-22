//! Full-stack loopback tests: OpenAI embeddings (`POST /v1/embeddings`).

use std::{
    path::PathBuf,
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
    control::registry::DeviceRegistry,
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
use serde_json::{Value, json};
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
        "bicycle-embeddings-{name}-{}-{nanos}",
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

/// Write a valid model manifest into the repository.
fn install_repo_model(repo_root: &PathBuf) {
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

async fn post_to(app: &axum::Router, uri: &str, body: Value) -> (StatusCode, String) {
    let request = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .header("authorization", "Bearer test-key");
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

/// Same deterministic 8-dim pseudo-embedding as `MockEngine::embed`, so tests
/// can assert exact float values.
fn expected_embedding(text: &str) -> Vec<f32> {
    let mut slots = [0u32; 8];
    for (index, byte) in text.bytes().enumerate() {
        let hash = (byte as u32).wrapping_mul(0x0100_0193) ^ index as u32;
        slots[index % 8] = slots[index % 8].wrapping_add(hash);
    }
    slots
        .iter()
        .map(|&value| (value % 2000) as f32 / 1000.0 - 1.0)
        .collect()
}

struct Fixture {
    app: axum::Router,
    worker: tokio::task::JoinHandle<Result<(), bicycle_worker_core::session::SessionError>>,
    dir: PathBuf,
}

async fn fixture(name: &str) -> Fixture {
    let dir = temp_dir(name);
    let repo_root = dir.join("repo");
    install_repo_model(&repo_root);

    let pairing = Arc::new(PairingManager::load_or_create(&dir, "Test-PC").unwrap());
    let pairing_secret = pairing.pairing_secret().0;
    let registry = Arc::new(std::sync::Mutex::new(
        DeviceRegistry::load(dir.join("devices.json")).unwrap(),
    ));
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

    let mut session_config = SessionConfig::new(format!("http://{addr}"), "phone-1", "", "Pixel");
    session_config.pairing_secret = pairing_secret;
    session_config.installed_models = vec![MODEL.into()];
    let session = Session::new(session_config, Box::new(MockEngine::default()));
    let worker = tokio::spawn(session.run());

    wait_for(|| async { connections.is_online("phone-1").await }).await;
    wait_for(|| async {
        scheduler
            .lock()
            .await
            .worker("phone-1")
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
    let sessions = Arc::new(SessionStore::open_in_memory().await.unwrap());
    let repo = Arc::new(ModelRepository::open(dir.join("repo")).unwrap());
    let downloads = DownloadManager::new(repo.clone(), 1).unwrap();
    let app = build_router(AppState {
        config: Arc::new(config),
        repo,
        registry,
        workers: connections.clone(),
        scheduler: scheduler.clone(),
        pairing,
        api_keys: Arc::new(bicycle_router::control::api_keys::ApiKeyStore::in_memory()),
        sessions,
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
    Fixture { app, worker, dir }
}

fn teardown(fixture: Fixture) {
    fixture.worker.abort();
    std::fs::remove_dir_all(fixture.dir).unwrap();
}

#[tokio::test]
async fn embeddings_end_to_end() {
    let fixture = fixture("embeddings").await;
    let app = &fixture.app;

    // Unknown model is a 404 in the OpenAI error shape.
    let (status, body) = post_to(
        app,
        "/v1/embeddings",
        json!({ "model": "nope", "input": "hi" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let error: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(error["error"]["code"], "model_not_found");

    // Empty input array is a 400.
    let (status, body) = post_to(
        app,
        "/v1/embeddings",
        json!({ "model": MODEL, "input": [] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // Unknown encoding_format is a 400.
    let (status, body) = post_to(
        app,
        "/v1/embeddings",
        json!({ "model": MODEL, "input": "hi", "encoding_format": "hex" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // Single string input: exact deterministic vector and usage.
    let (status, body) = post_to(
        app,
        "/v1/embeddings",
        json!({ "model": MODEL, "input": "hello" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let response: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(response["object"], "list");
    assert_eq!(response["model"], MODEL);
    assert_eq!(response["data"][0]["object"], "embedding");
    assert_eq!(response["data"][0]["index"], 0);
    let vector: Vec<f32> = serde_json::from_value(response["data"][0]["embedding"].clone())
        .expect("float array by default");
    assert_eq!(vector, expected_embedding("hello"));
    // 5 bytes -> 5 / 4 + 1 = 2 prompt tokens in the mock.
    assert_eq!(response["usage"]["prompt_tokens"], 2);
    assert_eq!(response["usage"]["total_tokens"], 2);

    // Batch input: one vector per entry, in order, summed usage.
    let (status, body) = post_to(
        app,
        "/v1/embeddings",
        json!({ "model": MODEL, "input": ["hi", "hello", "hi"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let response: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(response["data"].as_array().unwrap().len(), 3);
    for (index, text) in ["hi", "hello", "hi"].iter().enumerate() {
        assert_eq!(response["data"][index]["index"], index);
        let vector: Vec<f32> =
            serde_json::from_value(response["data"][index]["embedding"].clone()).unwrap();
        assert_eq!(vector, expected_embedding(text));
    }
    // 1 + 2 + 1 prompt tokens.
    assert_eq!(response["usage"]["prompt_tokens"], 4);

    // dimensions truncates longer vectors.
    let (status, body) = post_to(
        app,
        "/v1/embeddings",
        json!({ "model": MODEL, "input": "hello", "dimensions": 3 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let response: Value = serde_json::from_str(&body).unwrap();
    let vector: Vec<f32> =
        serde_json::from_value(response["data"][0]["embedding"].clone()).unwrap();
    assert_eq!(vector.len(), 3);
    assert_eq!(vector, expected_embedding("hello")[..3]);

    // encoding_format=base64 returns the f32 little-endian bytes encoded.
    // 8 floats -> 32 bytes -> 44 base64 characters.
    let (status, body) = post_to(
        app,
        "/v1/embeddings",
        json!({ "model": MODEL, "input": "hello", "encoding_format": "base64" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let response: Value = serde_json::from_str(&body).unwrap();
    let encoded = response["data"][0]["embedding"].as_str().unwrap();
    assert_eq!(encoded.len(), 44);

    teardown(fixture);
}
