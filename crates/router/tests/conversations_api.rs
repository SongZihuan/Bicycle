//! OpenAI-compatible Conversations API: CRUD, items and auth.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use bicycle_router::{
    config::RouterConfig,
    control::downloader::DownloadManager,
    control::pairing::PairingManager,
    control::registry::DeviceRegistry,
    control::repo::ModelRepository,
    control::scheduler::Scheduler,
    control::worker_link::ConnectionManager,
    conversations::store::SessionStore,
    http::{AppState, build_router},
};
use serde_json::{Value, json};
use tower::ServiceExt as _;

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-conversations-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn state(dir: &Path) -> AppState {
    let config = RouterConfig {
        bind: "127.0.0.1".into(),
        data_dir: dir.to_path_buf(),
        ..RouterConfig::default()
    };
    let repo = Arc::new(ModelRepository::open(dir.join("repo")).unwrap());
    let downloads = DownloadManager::new(repo.clone(), 1).unwrap();
    AppState {
        config: Arc::new(config),
        repo,
        registry: Arc::new(Mutex::new(
            DeviceRegistry::load(dir.join("devices.json")).unwrap(),
        )),
        workers: ConnectionManager::new(),
        scheduler: Arc::new(tokio::sync::Mutex::new(Scheduler::default())),
        pairing: Arc::new(PairingManager::load_or_create(dir, "Test-PC").unwrap()),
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
    }
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let body = match body {
        Some(value) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&value).unwrap())
        }
        None => Body::empty(),
    };
    let response = app
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, value)
}

#[tokio::test]
async fn conversations_and_items_crud() {
    let dir = temp_dir("crud");
    let app = build_router(state(&dir).await);

    // Create with metadata and one user item.
    let (status, created) = call(
        &app,
        "POST",
        "/v1/conversations",
        None,
        Some(json!({
            "metadata": { "origin": "test" },
            "items": [
                { "type": "message", "role": "user", "content": [
                    { "type": "input_text", "text": "你好" }
                ] }
            ]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(created["object"], "conversation");
    assert_eq!(created["metadata"]["origin"], "test");
    let id = created["id"].as_str().unwrap().to_owned();

    // Two items now: the user message plus... only one item was created.
    let (status, items) = call(
        &app,
        "GET",
        &format!("/v1/conversations/{id}/items"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(items["data"].as_array().unwrap().len(), 1);
    assert_eq!(items["data"][0]["role"], "user");
    assert_eq!(items["data"][0]["content"][0]["text"], "你好");
    let item_id = items["data"][0]["id"].as_str().unwrap().to_owned();

    // Add an assistant item.
    let (status, added) = call(
        &app,
        "POST",
        &format!("/v1/conversations/{id}/items"),
        None,
        Some(json!({
            "items": [{ "type": "message", "role": "assistant", "content": "回答" }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(added["data"][0]["content"][0]["type"], "output_text");

    // Get one item, list newest first.
    let (status, item) = call(
        &app,
        "GET",
        &format!("/v1/conversations/{id}/items/{item_id}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item["id"], item_id);

    let (status, page) = call(
        &app,
        "GET",
        &format!("/v1/conversations/{id}/items?limit=1&order=desc"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["data"].as_array().unwrap().len(), 1);
    assert_eq!(page["data"][0]["role"], "assistant");
    assert_eq!(page["has_more"], true);

    // List/update/get the conversation.
    let (status, listed) = call(&app, "GET", "/v1/conversations?order=asc", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["data"][0]["id"], id);

    let (status, updated) = call(
        &app,
        "POST",
        &format!("/v1/conversations/{id}"),
        None,
        Some(json!({ "metadata": { "title": "问候", "tag": "x" } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["metadata"]["title"], "问候");

    // Delete one item, then the conversation.
    let (status, _) = call(
        &app,
        "DELETE",
        &format!("/v1/conversations/{id}/items/{item_id}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(
        &app,
        "DELETE",
        &format!("/v1/conversations/{id}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = call(&app, "GET", &format!("/v1/conversations/{id}"), None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "conversation_not_found");

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn v1_conversations_require_a_key_when_configured() {
    let dir = temp_dir("auth");
    let mut app_state = state(&dir).await;
    Arc::get_mut(&mut app_state.config).unwrap().api.key = Some("sk-test".into());
    let app = build_router(app_state);

    let (status, body) = call(&app, "GET", "/v1/conversations", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "invalid_api_key");

    let (status, _) = call(&app, "GET", "/v1/conversations", Some("sk-test"), None).await;
    assert_eq!(status, StatusCode::OK);

    // The Azure-style header works too.
    let request = Request::builder()
        .method("GET")
        .uri("/v1/conversations")
        .header("api-key", "sk-test")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn chat_rejects_unknown_conversation_id() {
    let dir = temp_dir("chat");
    let model_dir = dir.join("repo").join("models").join("mock-model");
    std::fs::create_dir_all(&model_dir).unwrap();
    std::fs::write(
        model_dir.join("manifest.json"),
        serde_json::to_string(&json!({
            "id": "mock-model",
            "display_name": "Mock Model",
            "file": "mock.gguf",
            "size_bytes": 1024,
            "sha256": "a".repeat(64),
            "n_ctx_max": 4096,
            "sources": [{ "kind": "local", "url": "file:///tmp/mock.gguf" }]
        }))
        .unwrap(),
    )
    .unwrap();
    let app = build_router(state(&dir).await);

    let (status, body) = call(
        &app,
        "POST",
        "/v1/chat/completions",
        None,
        Some(json!({
            "model": "mock-model",
            "conversation_id": "does-not-exist",
            "messages": [{ "role": "user", "content": "hi" }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "conversation_not_found");

    std::fs::remove_dir_all(dir).unwrap();
}
