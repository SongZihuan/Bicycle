//! `/control/agents`: profile CRUD, validation and session binding.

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
        "bicycle-agent-api-{name}-{}-{nanos}",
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
async fn agent_profiles_crud_validation_and_session_binding() {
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
        kb: Arc::new(bicycle_router::kb::KbStore::open_in_memory().await.unwrap()),
        runtimes: Default::default(),
        downloads,
    });

    // Auth is required.
    let (status, _) = call(&app, "GET", "/control/agents", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Seeded profiles: default first, then the tool-capable one.
    let (status, list) = call(&app, "GET", "/control/agents", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
    let list = list.as_array().unwrap();
    assert_eq!(list[0]["id"], "default");
    assert_eq!(list[0]["max_tool_rounds"], 0);
    assert!(list.iter().any(|profile| profile["id"] == "tools"));

    // Create: validation catches an empty name.
    let (status, _) = call(
        &app,
        "POST",
        "/control/agents",
        Some(&token),
        Some(json!({ "name": "  " })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Create with an explicit id.
    let (status, created) = call(
        &app,
        "POST",
        "/control/agents",
        Some(&token),
        Some(json!({
            "id": "reviewer",
            "name": "代码审查",
            "system_prompt": "只审查，不改代码。",
            "allowed_tools": ["read_file"],
            "max_tool_rounds": 3
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["id"], "reviewer");
    assert_eq!(created["allowed_tools"], json!(["read_file"]));
    assert_eq!(created["max_tool_rounds"], 3);

    // Create without an id: one is generated.
    let (status, generated) = call(
        &app,
        "POST",
        "/control/agents",
        Some(&token),
        Some(json!({ "name": "自动命名" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let generated_id = generated["id"].as_str().unwrap().to_owned();
    assert!(generated_id.starts_with("agent-"), "{generated_id}");

    // Duplicate ids are rejected.
    let (status, _) = call(
        &app,
        "POST",
        "/control/agents",
        Some(&token),
        Some(json!({ "id": "reviewer", "name": "重复" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Read and update.
    let (status, fetched) = call(
        &app,
        "GET",
        "/control/agents/reviewer",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched["name"], "代码审查");

    let (status, updated) = call(
        &app,
        "PATCH",
        "/control/agents/reviewer",
        Some(&token),
        Some(json!({ "denied_tools": ["kb_search"], "max_tool_rounds": 5 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["denied_tools"], json!(["kb_search"]));
    assert_eq!(updated["max_tool_rounds"], 5);
    assert_eq!(updated["name"], "代码审查", "untouched fields are kept");

    // Unknown ids are 404s.
    let (status, _) = call(
        &app,
        "PATCH",
        "/control/agents/missing",
        Some(&token),
        Some(json!({ "name": "x" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Sessions bind to a profile, then fall back when it is deleted.
    let (status, session) = call(
        &app,
        "POST",
        "/control/sessions",
        Some(&token),
        Some(json!({ "model_id": "mock-model", "agent_id": "reviewer" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let session_id = session["id"].as_str().unwrap().to_owned();
    assert_eq!(session["agent_id"], "reviewer");

    let (status, rebound) = call(
        &app,
        "PATCH",
        &format!("/control/sessions/{session_id}"),
        Some(&token),
        Some(json!({ "agent_id": "tools" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rebound["agent_id"], "tools");

    // An unknown profile cannot be bound.
    let (status, _) = call(
        &app,
        "PATCH",
        &format!("/control/sessions/{session_id}"),
        Some(&token),
        Some(json!({ "agent_id": "missing" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = call(
        &app,
        "DELETE",
        "/control/agents/tools",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, detail) = call(
        &app,
        "GET",
        &format!("/control/sessions/{session_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(detail["session"]["agent_id"], Value::Null);

    // The default profile is protected.
    let (status, _) = call(
        &app,
        "DELETE",
        "/control/agents/default",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Delete the rest.
    let (status, body) = call(
        &app,
        "DELETE",
        "/control/agents/reviewer",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["deleted"], "reviewer");
    let (status, _) = call(
        &app,
        "DELETE",
        "/control/agents/reviewer",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    std::fs::remove_dir_all(dir).unwrap();
}
