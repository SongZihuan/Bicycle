//! `/control/*` API: pairing-token auth, overview snapshot and worker model
//! control against a real loopback worker session with a `MockEngine`.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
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
    control::worker_link::WorkerLink,
    conversations::store::SessionStore,
    http::{AppState, build_router},
};
use bicycle_worker_core::{
    engine::MockEngine,
    session::{Session, SessionConfig},
};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio_stream::wrappers::TcpListenerStream;
use tower::ServiceExt as _;

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-desktop-{name}-{}-{nanos}",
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

fn write_model(root: &Path, id: &str) {
    let dir = root.join("models").join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let manifest = json!({
        "id": id,
        "display_name": "Mock Model",
        "family": "mock",
        "quant": "Q4_K_M",
        "params_b": 3.0,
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
async fn overview_auth_and_worker_model_control() {
    let dir = temp_dir("overview");
    let config = RouterConfig {
        bind: "127.0.0.1".into(),
        data_dir: dir.clone(),
        repo: bicycle_router::config::RepoConfig {
            path: dir.join("repo"),
            max_size_gb: 10,
            local_dirs: Vec::new(),
        },
        ..RouterConfig::default()
    };
    write_model(&config.repo.path, "mock-model");

    let pairing = Arc::new(PairingManager::load_or_create(&dir, "Test-PC").unwrap());
    let control_token = pairing.identity().token.clone();
    let pairing_secret = pairing.pairing_secret().0;

    // A paired but offline phone must still show up in the overview.
    let mut registry = DeviceRegistry::load(dir.join("devices.json")).unwrap();
    registry.upsert(bicycle_router::control::registry::DeviceEntry {
        id: "phone-off".into(),
        name: "Offline Pixel".into(),
        fingerprint: "sha256:ab".into(),
        token: "device-token".into(),
        platform: Some("android".into()),
        model: Some("Pixel 8".into()),
        os_version: Some("Android 14".into()),
        app_version: Some("0.1.0".into()),
        default_model: Some("qwen2.5-7b".into()),
        last_addr: Some("192.168.1.20:7443".into()),
        last_seen: Some("1730000000".into()),
        name_locked: false,
    });
    registry.save().unwrap();

    let scheduler = Arc::new(Mutex::new(Scheduler::default()));
    let registry = Arc::new(std::sync::Mutex::new(registry));
    let link = WorkerLink::new(pairing.clone(), registry.clone(), scheduler.clone());
    let connections = link.connections.clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(link.into_server())
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
            .unwrap();
    });

    let mut session_config =
        SessionConfig::new(format!("http://{addr}"), "phone-1", String::new(), "Pixel");
    session_config.pairing_secret = pairing_secret;
    let session = Session::new(session_config, Box::new(MockEngine::default()));
    let worker = tokio::spawn(session.run());
    wait_for(|| async { connections.is_online("phone-1").await }).await;

    let repo = Arc::new(ModelRepository::open(config.repo.path.clone()).unwrap());
    let downloads = DownloadManager::new(repo.clone(), 10).unwrap();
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

    // `/control/*` is guarded by the pairing token.
    let (status, _) = call(&app, "GET", "/control/overview", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, overview) =
        call(&app, "GET", "/control/overview", Some(&control_token), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(overview["router"]["name"], "Test-PC");
    assert_eq!(overview["models"][0]["id"], "mock-model");
    let workers = overview["workers"].as_array().unwrap();
    assert_eq!(
        workers.len(),
        2,
        "one online worker and one paired offline device"
    );
    let online = workers
        .iter()
        .find(|w| w["device_id"] == "phone-1")
        .unwrap();
    assert_eq!(online["online"], true);
    let offline = workers
        .iter()
        .find(|w| w["device_id"] == "phone-off")
        .unwrap();
    assert_eq!(offline["online"], false);
    assert_eq!(offline["last_addr"], "192.168.1.20:7443");
    assert_eq!(offline["default_model"], "qwen2.5-7b");

    // Load the mock model on the connected worker.
    let (status, outcome) = call(
        &app,
        "POST",
        "/control/workers/phone-1/load",
        Some(&control_token),
        Some(json!({ "model_id": "mock-model", "n_ctx": 2048 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(outcome["state"], "ready");
    assert_eq!(outcome["model_id"], "mock-model");

    // Unload it again.
    let (status, outcome) = call(
        &app,
        "POST",
        "/control/workers/phone-1/unload",
        Some(&control_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(outcome["state"], "unloaded");

    // Unknown/offline workers are a 404, never a hang.
    let (status, _) = call(
        &app,
        "POST",
        "/control/workers/phone-off/load",
        Some(&control_token),
        Some(json!({ "model_id": "mock-model" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Missing model id is rejected before touching the link.
    let (status, _) = call(
        &app,
        "POST",
        "/control/workers/phone-1/load",
        Some(&control_token),
        Some(json!({ "model_id": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Pairing: QR payload carries the current secret and the worker endpoint.
    let (status, pairing) = call(&app, "GET", "/control/pairing", Some(&control_token), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(pairing["qr_svg"].as_str().unwrap().starts_with("<svg"));
    assert!(pairing["endpoint"].as_str().unwrap().ends_with(":8444"));
    let payload = bicycle_protocol::pairing::PairingPayload::from_qr_string(
        pairing["payload"].as_str().unwrap(),
    )
    .unwrap();
    assert_eq!(payload.token, pairing["secret"].as_str().unwrap());

    // Pairing approval endpoints: nothing pending, unknown ids are a 409.
    let (status, pending) = call(
        &app,
        "GET",
        "/control/pairing/requests",
        Some(&control_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(pending, json!([]));
    let (status, _) = call(
        &app,
        "POST",
        "/control/pairing/requests/nope",
        Some(&control_token),
        Some(json!({ "approve": true })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = call(&app, "GET", "/control/pairing/requests", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Rotating invalidates the old QR.
    let (status, rotated) = call(
        &app,
        "POST",
        "/control/pairing/rotate",
        Some(&control_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(rotated["secret"], pairing["secret"]);

    // Paired devices can be renamed from the console; the new name is
    // persisted and survives the next overview poll.
    let (status, renamed) = call(
        &app,
        "PATCH",
        "/control/devices/phone-off",
        Some(&control_token),
        Some(json!({ "name": "Desk Phone" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(renamed["name"], "Desk Phone");
    let (_, overview) = call(&app, "GET", "/control/overview", Some(&control_token), None).await;
    let offline = overview["workers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["device_id"] == "phone-off")
        .unwrap();
    assert_eq!(offline["name"], "Desk Phone");
    assert_eq!(offline["paired"], true);
    assert_eq!(offline["last_seen"], "1730000000");

    // Empty or oversized names are rejected.
    let (status, _) = call(
        &app,
        "PATCH",
        "/control/devices/phone-off",
        Some(&control_token),
        Some(json!({ "name": "  " })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = call(
        &app,
        "PATCH",
        "/control/devices/phone-off",
        Some(&control_token),
        Some(json!({ "name": "x".repeat(65) })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Unknown devices are a 404.
    let (status, _) = call(
        &app,
        "PATCH",
        "/control/devices/nope",
        Some(&control_token),
        Some(json!({ "name": "Ghost" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Removing a paired device forgets it (and drops any live connection).
    let (status, removed) = call(
        &app,
        "DELETE",
        "/control/devices/phone-off",
        Some(&control_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(removed["removed"], "phone-off");
    let (_, overview) = call(&app, "GET", "/control/overview", Some(&control_token), None).await;
    assert!(
        overview["workers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|w| w["device_id"] != "phone-off")
    );
    let (status, _) = call(
        &app,
        "DELETE",
        "/control/devices/phone-off",
        Some(&control_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    worker.abort();
    std::fs::remove_dir_all(dir).unwrap();
}
