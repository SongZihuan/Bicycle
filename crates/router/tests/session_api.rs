//! `/control/sessions`: CRUD, pagination and auth for the chat history surface.

use std::{
    path::PathBuf,
    sync::Arc,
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
    conversations::store::{MessageMeta, MessageStatus, SessionStore},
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
        "bicycle-session-api-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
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
async fn sessions_crud_pagination_and_auth() {
    let dir = temp_dir("crud");
    let config = RouterConfig {
        bind: "127.0.0.1".into(),
        data_dir: dir.clone(),
        ..RouterConfig::default()
    };
    let pairing = Arc::new(PairingManager::load_or_create(&dir, "Test-PC").unwrap());
    let token = pairing.identity().token.clone();
    let sessions = Arc::new(SessionStore::open_in_memory().await.unwrap());
    let repo = Arc::new(ModelRepository::open(dir.join("repo")).unwrap());
    let downloads = DownloadManager::new(repo.clone(), 1).unwrap();

    let app = build_router(AppState {
        config: Arc::new(config),
        repo,
        registry: Arc::new(std::sync::Mutex::new(
            DeviceRegistry::load(dir.join("devices.json")).unwrap(),
        )),
        workers: ConnectionManager::new(),
        scheduler: Arc::new(tokio::sync::Mutex::new(Scheduler::default())),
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

    // Auth is required.
    let (status, _) = call(&app, "GET", "/control/sessions", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Create: a model is required, the title defaults.
    let (status, _) = call(
        &app,
        "POST",
        "/control/sessions",
        Some(&token),
        Some(json!({ "model_id": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, created) = call(
        &app,
        "POST",
        "/control/sessions",
        Some(&token),
        Some(json!({ "model_id": "mock-model" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(created["title"], "新对话");
    assert_eq!(created["message_count"], 0);

    // Seed a finished turn directly through the store.
    sessions
        .append_with(
            &id,
            "user",
            "你好",
            MessageStatus::Complete,
            &MessageMeta::default(),
        )
        .await
        .unwrap();
    sessions
        .append_with(
            &id,
            "assistant",
            "你好！",
            MessageStatus::Partial,
            &MessageMeta {
                model_id: Some("mock-model".into()),
                prompt_tokens: Some(4),
                completion_tokens: Some(2),
                ..MessageMeta::default()
            },
        )
        .await
        .unwrap();

    // List.
    let (status, page) = call(&app, "GET", "/control/sessions", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(page["sessions"][0]["message_count"], 2);

    // Detail with one message per page.
    let (status, detail) = call(
        &app,
        "GET",
        &format!("/control/sessions/{id}?limit=1"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["session"]["id"], id);
    assert_eq!(detail["messages"]["messages"].as_array().unwrap().len(), 1);
    let before = detail["messages"]["next_before"].as_i64().unwrap();

    let (status, older) = call(
        &app,
        "GET",
        &format!("/control/sessions/{id}?limit=10&before={before}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(older["messages"]["messages"].as_array().unwrap().len(), 1);
    assert_eq!(older["messages"]["messages"][0]["content"], "你好");

    // Rename and re-model.
    let (status, updated) = call(
        &app,
        "PATCH",
        &format!("/control/sessions/{id}"),
        Some(&token),
        Some(json!({ "title": "问候", "model_id": "other-model" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["title"], "问候");
    assert_eq!(updated["model_id"], "other-model");

    // Delete, then everything is gone.
    let (status, body) = call(
        &app,
        "DELETE",
        &format!("/control/sessions/{id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["deleted"], id);

    let (status, _) = call(
        &app,
        "GET",
        &format!("/control/sessions/{id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(
        &app,
        "DELETE",
        &format!("/control/sessions/{id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    std::fs::remove_dir_all(dir).unwrap();
}
