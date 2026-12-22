//! Full-stack loopback test: worker session + worker link + axum Anthropic
//! Messages API.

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
        "bicycle-anthropic-{name}-{}-{nanos}",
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

async fn post_messages(app: &axum::Router, body: Value) -> (StatusCode, String) {
    let request = Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .header("anthropic-version", "2023-06-01");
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

#[tokio::test]
async fn anthropic_messages_end_to_end() {
    let dir = temp_dir("messages");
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
        sessions: sessions.clone(),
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

    // Unknown model is a 404 with the Anthropic error shape.
    let (status, body) = post_messages(
        &app,
        json!({
            "model": "nope",
            "max_tokens": 64,
            "messages": [{ "role": "user", "content": "hi" }]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let error: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(error["type"], "error");
    assert_eq!(error["error"]["type"], "not_found_error");

    // Non-streaming message: system prompt, content blocks and usage.
    let (status, body) = post_messages(
        &app,
        json!({
            "model": MODEL,
            "max_tokens": 64,
            "system": [{ "type": "text", "text": "You are helpful." }],
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "hi" }] }
            ],
            "metadata": { "user_id": "u1" }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let response: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(response["type"], "message");
    assert_eq!(response["role"], "assistant");
    assert_eq!(response["content"][0]["type"], "text");
    assert_eq!(response["content"][0]["text"], "Hello from mock!");
    assert_eq!(response["stop_reason"], "end_turn");
    // Mock tokenizer: len/4 + 1 per message (system 16 chars + "hi").
    assert_eq!(response["usage"]["input_tokens"], 6);
    assert_eq!(response["usage"]["output_tokens"], 4);

    // The turn is persisted under the metadata user id affinity.
    let stored = sessions.messages("u1").await.unwrap();
    assert_eq!(stored.len(), 2, "user + assistant are persisted");
    assert_eq!(stored[1].content, "Hello from mock!");

    // Stop sequences truncate the reply and name the matched sequence.
    let (status, body) = post_messages(
        &app,
        json!({
            "model": MODEL,
            "max_tokens": 64,
            "messages": [{ "role": "user", "content": "hi" }],
            "stop_sequences": ["mock"]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let response: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(response["content"][0]["text"], "Hello from ");
    assert_eq!(response["stop_reason"], "stop_sequence");
    assert_eq!(response["stop_sequence"], "mock");

    // Streaming: named SSE events reassemble into the same text.
    let (status, body) = post_messages(
        &app,
        json!({
            "model": MODEL,
            "max_tokens": 64,
            "messages": [{ "role": "user", "content": "hi" }],
            "stream": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.trim_end().ends_with("data: [DONE]"), "{body}");

    let mut events: Vec<(String, Value)> = Vec::new();
    let mut lines = body.lines();
    while let Some(line) = lines.next() {
        let Some(name) = line.strip_prefix("event: ") else {
            continue;
        };
        let data = lines.next().unwrap().strip_prefix("data: ").unwrap();
        if data == "[DONE]" {
            continue;
        }
        events.push((name.to_owned(), serde_json::from_str(data).unwrap()));
    }

    let names: Vec<&str> = events.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names.first(), Some(&"message_start"), "{names:?}");
    assert_eq!(names.last(), Some(&"message_stop"), "{names:?}");
    assert!(names.contains(&"content_block_start"), "{names:?}");
    assert!(names.contains(&"content_block_delta"), "{names:?}");
    assert!(names.contains(&"content_block_stop"), "{names:?}");
    assert!(names.contains(&"message_delta"), "{names:?}");

    let mut text = String::new();
    for (name, event) in &events {
        if *name == "content_block_delta" {
            text.push_str(event["delta"]["text"].as_str().unwrap());
        }
    }
    assert_eq!(text, "Hello from mock!");

    let start = &events[0].1;
    assert_eq!(start["message"]["usage"]["input_tokens"], 1);
    let delta = events
        .iter()
        .find(|(name, _)| name == "message_delta")
        .map(|(_, event)| event)
        .unwrap();
    assert_eq!(delta["delta"]["stop_reason"], "end_turn");
    assert_eq!(delta["usage"]["output_tokens"], 4);

    worker.abort();
    std::fs::remove_dir_all(dir).unwrap();
}
