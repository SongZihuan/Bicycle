//! OpenAI-compatible API: key auth, parameter validation and error shapes.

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
    config::{RepoConfig, RouterConfig},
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
    let dir =
        std::env::temp_dir().join(format!("bicycle-api-{name}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_model(root: &Path, id: &str) {
    let dir = root.join("models").join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let manifest = json!({
        "id": id,
        "display_name": "Mock Model",
        "file": "mock.gguf",
        "size_bytes": 1024,
        "sha256": "a".repeat(64),
        "n_ctx_max": 4096,
        "sources": [{ "kind": "local", "url": "file:///tmp/mock.gguf" }]
    });
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

async fn state(dir: &Path) -> AppState {
    let config = RouterConfig {
        bind: "127.0.0.1".into(),
        data_dir: dir.to_path_buf(),
        repo: RepoConfig {
            path: dir.join("repo"),
            max_size_gb: 1,
            local_dirs: Vec::new(),
        },
        ..RouterConfig::default()
    };
    write_model(&config.repo.path, "mock-model");
    let repo = Arc::new(ModelRepository::open(dir.join("repo")).unwrap());
    let downloads = DownloadManager::new(repo.clone(), config.repo.max_size_gb).unwrap();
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
async fn v1_requires_api_key() {
    let dir = temp_dir("auth");
    let mut app_state = state(&dir).await;
    Arc::get_mut(&mut app_state.config).unwrap().api.key = Some("sk-test".into());
    let app = build_router(app_state);

    let (status, body) = call(&app, "GET", "/v1/models", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "invalid_api_key");

    let (status, _) = call(&app, "GET", "/v1/models", Some("wrong"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, body) = call(&app, "GET", "/v1/models?all=true", Some("sk-test"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"][0]["id"], "mock-model");

    // Health and the model file server are not behind the OpenAI key.
    let (status, _) = call(&app, "GET", "/healthz", None, None).await;
    assert_eq!(status, StatusCode::OK);

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn v1_accepts_typed_bearer_and_fallback_key_headers() {
    let dir = temp_dir("auth-headers");
    let mut app_state = state(&dir).await;
    Arc::get_mut(&mut app_state.config).unwrap().api.key = Some("sk-test".into());
    let app = build_router(app_state);

    let get_with = |headers: &[(&str, &str)]| {
        let mut builder = Request::builder().method("GET").uri("/v1/models?all=true");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let request = builder.body(Body::empty()).unwrap();
        let app = app.clone();
        async move { app.oneshot(request).await.unwrap().status() }
    };

    // Bearer scheme is case-insensitive.
    assert_eq!(
        get_with(&[("authorization", "bearer sk-test")]).await,
        StatusCode::OK
    );
    // Non-Bearer Authorization does not block the `api-key` / `x-api-key` fallback.
    assert_eq!(
        get_with(&[("authorization", "Basic abc"), ("api-key", "sk-test")]).await,
        StatusCode::OK
    );
    assert_eq!(get_with(&[("x-api-key", "sk-test")]).await, StatusCode::OK);

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn v1_falls_back_to_auth_token() {
    let dir = temp_dir("fallback");
    let mut app_state = state(&dir).await;
    Arc::get_mut(&mut app_state.config).unwrap().auth_token = Some("lan-token".into());
    let app = build_router(app_state);

    let (status, _) = call(&app, "GET", "/v1/models", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = call(&app, "GET", "/v1/models", Some("lan-token"), None).await;
    assert_eq!(status, StatusCode::OK);

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn v1_models_lists_only_usable_models_by_default() {
    let dir = temp_dir("models-filter");
    let app = build_router(state(&dir).await);

    // No worker is connected, so nothing is usable by default.
    let (status, body) = call(&app, "GET", "/v1/models", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["data"].as_array().unwrap().is_empty());

    // ?all=true restores the full repository (manifest exists, no weights).
    let (status, body) = call(&app, "GET", "/v1/models?all=true", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"].as_array().unwrap().len(), 1);

    // ?downloaded=true only keeps models whose weights are on the PC.
    let (status, body) = call(
        &app,
        "GET",
        "/v1/models?all=true&downloaded=true",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["data"].as_array().unwrap().is_empty());

    // Malformed values are rejected.
    let (status, _) = call(&app, "GET", "/v1/models?all=maybe", None, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn v1_models_register_only_loaded_worker_models() {
    use bicycle_protocol::v1::DeviceStatus;
    use bicycle_router::control::worker_link::WorkerHandle;
    use tokio_util::sync::CancellationToken;

    let dir = temp_dir("models-loaded-only");
    write_model(&dir.join("repo"), "installed-not-loaded");
    let state = state(&dir).await;
    let workers = state.workers.clone();
    let app = build_router(state);

    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    workers
        .register(
            "phone-1".into(),
            WorkerHandle {
                tx,
                status: DeviceStatus {
                    device_id: "phone-1".into(),
                    active_model: "mock-model".into(),
                    installed_models: vec!["mock-model".into(), "installed-not-loaded".into()],
                    ..DeviceStatus::default()
                },
                supports_embeddings: false,
                default_sampling: None,
                last_seen: std::time::Instant::now(),
                pending: std::collections::HashMap::new(),
                connection_id: 0,
                cancel: CancellationToken::new(),
            },
        )
        .await;

    // Only the loaded model is registered; the installed-but-unloaded one is not.
    let (status, body) = call(&app, "GET", "/v1/models", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"].as_array().unwrap().len(), 1);
    assert_eq!(body["data"][0]["id"], "mock-model");

    let (status, _) = call(&app, "GET", "/v1/models/mock-model", None, None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = call(&app, "GET", "/v1/models/installed-not-loaded", None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "model_not_found");

    // Switching the loaded model on the device updates the list.
    workers
        .set_active_model("phone-1", Some("installed-not-loaded"))
        .await;
    let (_, body) = call(&app, "GET", "/v1/models", None, None).await;
    assert_eq!(body["data"][0]["id"], "installed-not-loaded");
    assert_eq!(body["data"].as_array().unwrap().len(), 1);

    // Unloading removes it from the list, while ?all=true still shows the repo.
    workers.set_active_model("phone-1", None).await;
    let (_, body) = call(&app, "GET", "/v1/models", None, None).await;
    assert!(body["data"].as_array().unwrap().is_empty());
    let (_, body) = call(&app, "GET", "/v1/models?all=true", None, None).await;
    assert_eq!(body["data"].as_array().unwrap().len(), 2);

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn v1_validates_parameters_and_model() {
    let dir = temp_dir("validate");
    let app = build_router(state(&dir).await);

    let chat = |body: Value| {
        let app = app.clone();
        async move { call(&app, "POST", "/v1/chat/completions", None, Some(body)).await }
    };

    let (status, body) = chat(json!({
        "model": "mock-model",
        "messages": [{ "role": "user", "content": "hi" }],
        "n": 2
    }))
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["param"], "n");

    let (status, body) = chat(json!({
        "model": "mock-model",
        "messages": [{ "role": "user", "content": "hi" }],
        "tools": { "not": "an array" }
    }))
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["param"], "tools");

    // JSON mode is accepted; without a worker it fails at placement.
    let (status, body) = chat(json!({
        "model": "mock-model",
        "messages": [{ "role": "user", "content": "hi" }],
        "response_format": { "type": "json_object" }
    }))
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "no_worker");

    // Empty `messages` violates the OpenAPI `minItems: 1` constraint.
    let (status, body) = chat(json!({ "model": "mock-model", "messages": [] })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["param"], "messages");

    // `tool_choice` other than `"none"` needs a tool engine.
    let (status, body) = chat(json!({
        "model": "mock-model",
        "messages": [{ "role": "user", "content": "hi" }],
        "tool_choice": "required"
    }))
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["param"], "tool_choice");

    // OpenAPI no-op defaults pass validation and reach placement (503 with no worker).
    for body in [json!({
        "model": "mock-model",
        "messages": [{ "role": "user", "content": "hi" }],
        "tools": [],
        "tool_choice": "none",
        "response_format": { "type": "text" },
        "seed": -42
    })] {
        let (status, body) = chat(body).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(body["error"]["code"], "no_worker");
    }

    // Schema/type mismatches are reported as structured OpenAI 400 errors,
    // not Axum's plain-text 422.
    let (status, body) = call(
        &app,
        "POST",
        "/v1/embeddings",
        None,
        Some(json!({ "model": "mock-model", "input": "hi", "encoding_format": "hex" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["type"], "invalid_request_error");

    let (status, body) = call(
        &app,
        "POST",
        "/v1/embeddings",
        None,
        Some(json!({ "model": "mock-model", "input": [1, 2, 3] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["param"], "input");

    let (status, body) = call(
        &app,
        "POST",
        "/v1/completions",
        None,
        Some(json!({ "model": "mock-model", "prompt": [[1, 2], [3]] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["param"], "prompt");

    let (status, body) =
        chat(json!({ "model": "nope", "messages": [{ "role": "user", "content": "hi" }] })).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "model_not_found");

    // A valid request with no phone connected is a clear 503, not a hang.
    let (status, body) =
        chat(json!({ "model": "mock-model", "messages": [{ "role": "user", "content": "hi" }] }))
            .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "no_worker");

    std::fs::remove_dir_all(dir).unwrap();
}
