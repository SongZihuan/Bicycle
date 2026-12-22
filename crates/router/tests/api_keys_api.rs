//! `/control/api-keys` management and its effect on `/v1` auth.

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
    control::api_keys::{ApiKeyStore, SCOPE_CONVERSATIONS, SCOPE_INFERENCE},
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
        "bicycle-api-keys-api-{name}-{}-{nanos}",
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
        api_keys: Arc::new(ApiKeyStore::in_memory()),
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
async fn keys_are_minted_listed_rotated_and_revoked() {
    let dir = temp_dir("lifecycle");
    let app_state = state(&dir).await;
    let admin = app_state.pairing.identity().token.clone();
    let app = build_router(app_state);

    // Management requires the pairing token.
    let (status, _) = call(&app, "GET", "/control/api-keys", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Mint an inference key.
    let (status, created) = call(
        &app,
        "POST",
        "/control/api-keys",
        Some(&admin),
        Some(json!({ "name": "laptop", "scopes": [SCOPE_INFERENCE] })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = created["id"].as_str().unwrap().to_owned();
    let secret = created["secret"].as_str().unwrap().to_owned();
    assert!(secret.starts_with("sk-bicycle-"));
    assert_eq!(created["name"], "laptop");

    // The secret works, the wrong one does not.
    let (status, _) = call(&app, "GET", "/v1/models", Some(&secret), None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = call(&app, "GET", "/v1/models", Some("sk-bicycle-nope"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "invalid_api_key");

    // Scope: inference key cannot manage conversations.
    let (status, body) = call(&app, "GET", "/v1/conversations", Some(&secret), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "insufficient_permissions");

    // The list never exposes the secret.
    let (status, listed) = call(&app, "GET", "/control/api-keys", Some(&admin), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["id"], id);
    assert!(listed[0].get("secret").is_none());
    assert!(!listed.to_string().contains(&secret));

    // Disable: the key stops working immediately.
    let (status, updated) = call(
        &app,
        "PATCH",
        &format!("/control/api-keys/{id}"),
        Some(&admin),
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["enabled"], false);
    let (status, _) = call(&app, "GET", "/v1/models", Some(&secret), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Rotate: the old secret dies, the new one works.
    let (status, rotated) = call(
        &app,
        "POST",
        &format!("/control/api-keys/{id}/rotate"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rotated_secret = rotated["secret"].as_str().unwrap().to_owned();
    assert_ne!(rotated_secret, secret);

    // Re-enable and use the rotated secret.
    let (status, _) = call(
        &app,
        "PATCH",
        &format!("/control/api-keys/{id}"),
        Some(&admin),
        Some(json!({ "enabled": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(&app, "GET", "/v1/models", Some(&rotated_secret), None).await;
    assert_eq!(status, StatusCode::OK);

    // Delete: gone from the list and from auth.
    let (status, _) = call(
        &app,
        "DELETE",
        &format!("/control/api-keys/{id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(&app, "GET", "/v1/models", Some(&rotated_secret), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn conversation_only_key_cannot_run_inference() {
    let dir = temp_dir("scopes");
    let app_state = state(&dir).await;
    let admin = app_state.pairing.identity().token.clone();
    let app = build_router(app_state);

    let (_, created) = call(
        &app,
        "POST",
        "/control/api-keys",
        Some(&admin),
        Some(json!({ "name": "history", "scopes": [SCOPE_CONVERSATIONS] })),
    )
    .await;
    let secret = created["secret"].as_str().unwrap();

    let (status, _) = call(&app, "GET", "/v1/conversations", Some(secret), None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(&app, "GET", "/v1/models", Some(secret), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    std::fs::remove_dir_all(dir).unwrap();
}
