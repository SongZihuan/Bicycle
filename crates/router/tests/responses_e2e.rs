//! Full-stack loopback tests: OpenAI Responses API and legacy completions.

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
        "bicycle-responses-{name}-{}-{nanos}",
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
async fn responses_api_end_to_end() {
    let fixture = fixture("responses").await;
    let app = &fixture.app;

    // Unknown model is a 404 in the OpenAI error shape.
    let (status, body) = post_to(
        app,
        "/v1/responses",
        json!({ "model": "nope", "input": "hi" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let error: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(error["error"]["code"], "model_not_found");

    // Tools are rejected explicitly.
    let (status, body) = post_to(
        app,
        "/v1/responses",
        json!({
            "model": MODEL,
            "input": "hi",
            "tools": [{ "type": "function", "function": { "name": "x" } }]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // Non-streaming: instructions + plain text input.
    let (status, body) = post_to(
        app,
        "/v1/responses",
        json!({
            "model": MODEL,
            "instructions": "You are helpful.",
            "input": "hi",
            "max_output_tokens": 64
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let response: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(response["object"], "response");
    assert_eq!(response["status"], "completed");
    assert_eq!(response["model"], MODEL);
    assert_eq!(response["instructions"], "You are helpful.");
    assert_eq!(response["output"][0]["type"], "message");
    assert_eq!(response["output"][0]["role"], "assistant");
    assert_eq!(response["output"][0]["content"][0]["type"], "output_text");
    assert_eq!(
        response["output"][0]["content"][0]["text"],
        "Hello from mock!"
    );
    assert_eq!(response["usage"]["output_tokens"], 4);

    // Non-streaming: input as message items, stop sequences truncate.
    let (status, body) = post_to(
        app,
        "/v1/responses",
        json!({
            "model": MODEL,
            "input": [
                { "role": "user", "content": "hi" }
            ],
            "stop": ["mock"]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let response: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(response["output"][0]["content"][0]["text"], "Hello from ");
    assert_eq!(response["usage"]["output_tokens"], 4);

    // Streaming: the event sequence follows the Responses API.
    let (status, body) = post_to(
        app,
        "/v1/responses",
        json!({
            "model": MODEL,
            "input": "hi",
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
    assert_eq!(names.first(), Some(&"response.created"), "{names:?}");
    assert_eq!(names.last(), Some(&"response.completed"), "{names:?}");
    for expected in [
        "response.output_item.done",
        "response.content_part.added",
        "response.output_text.delta",
        "response.output_text.done",
        "response.content_part.done",
    ] {
        assert!(names.contains(&expected), "missing {expected}: {names:?}");
    }

    let mut text = String::new();
    for (name, event) in &events {
        if *name == "response.output_text.delta" {
            text.push_str(event["delta"].as_str().unwrap());
        }
    }
    assert_eq!(text, "Hello from mock!");

    let completed = events.last().unwrap().1.clone();
    assert_eq!(completed["response"]["status"], "completed");
    assert_eq!(
        completed["response"]["output"][0]["content"][0]["text"],
        "Hello from mock!"
    );
    assert_eq!(completed["response"]["usage"]["output_tokens"], 4);

    teardown(fixture);
}

#[tokio::test]
async fn legacy_completions_end_to_end() {
    let fixture = fixture("completions").await;
    let app = &fixture.app;

    // Batch prompts are rejected.
    let (status, body) = post_to(
        app,
        "/v1/completions",
        json!({ "model": MODEL, "prompt": ["a", "b"] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // Non-streaming text completion.
    let (status, body) = post_to(
        app,
        "/v1/completions",
        json!({ "model": MODEL, "prompt": "Say hello", "max_tokens": 64 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let response: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(response["object"], "text_completion");
    assert_eq!(response["choices"][0]["text"], "Hello from mock!");
    assert_eq!(response["choices"][0]["index"], 0);
    assert_eq!(response["choices"][0]["finish_reason"], "stop");
    assert_eq!(response["usage"]["completion_tokens"], 4);

    // Stop sequences truncate.
    let (status, body) = post_to(
        app,
        "/v1/completions",
        json!({ "model": MODEL, "prompt": "Say hello", "stop": ["mock"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let response: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(response["choices"][0]["text"], "Hello from ");

    // Streaming: text chunks reassemble, finish chunk closes the stream.
    let (status, body) = post_to(
        app,
        "/v1/completions",
        json!({ "model": MODEL, "prompt": "Say hello", "stream": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.trim_end().ends_with("data: [DONE]"), "{body}");

    let mut text = String::new();
    let mut saw_finish = false;
    for line in body.lines() {
        let Some(data) = line.strip_prefix("data: ") else {
            continue;
        };
        if data == "[DONE]" {
            continue;
        }
        let chunk: Value = serde_json::from_str(data).unwrap();
        assert_eq!(chunk["object"], "text_completion");
        if let Some(piece) = chunk["choices"][0]["text"].as_str() {
            text.push_str(piece);
        }
        if let Some(reason) = chunk["choices"][0]["finish_reason"].as_str() {
            saw_finish = true;
            assert_eq!(reason, "stop");
        }
    }
    assert_eq!(text, "Hello from mock!");
    assert!(saw_finish, "stream must end with a finish chunk");

    teardown(fixture);
}

#[tokio::test]
async fn unsupported_endpoints_return_structured_501() {
    let fixture = fixture("unsupported").await;
    let app = &fixture.app;

    for uri in [
        "/v1/images/generations",
        "/v1/audio/speech",
        "/v1/audio/transcriptions",
    ] {
        let (status, body) = post_to(app, uri, json!({ "model": MODEL, "input": "hi" })).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{uri}: {body}");
        let error: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(error["error"]["code"], "not_supported", "{uri}: {body}");
    }

    teardown(fixture);
}
