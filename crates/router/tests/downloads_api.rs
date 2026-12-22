//! `/control/downloads*` and `DELETE /control/models/{id}`: auth, queueing a model,
//! watching it finish and deleting it again.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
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
use sha2::{Digest, Sha256};
use tower::ServiceExt as _;

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-dl-api-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Install a manifest with a local source and return the source bytes.
fn write_model(root: &Path, id: &str, source: &Path) -> Vec<u8> {
    let bytes: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(source, &bytes).unwrap();
    let dir = root.join("models").join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let manifest = json!({
        "id": id,
        "display_name": "Mock Model",
        "file": "mock.gguf",
        "size_bytes": bytes.len(),
        "sha256": sha256_hex(&bytes),
        "n_ctx_max": 4096,
        "sources": [{ "kind": "local", "url": source.display().to_string() }]
    });
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
    bytes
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
async fn download_lifecycle_over_the_control_api() {
    let dir = temp_dir("lifecycle");
    let config = RouterConfig {
        bind: "127.0.0.1".into(),
        data_dir: dir.clone(),
        repo: RepoConfig {
            path: dir.join("repo"),
            max_size_gb: 1,
            local_dirs: Vec::new(),
        },
        ..RouterConfig::default()
    };
    let bytes = write_model(&config.repo.path, "mock-model", &dir.join("source.gguf"));

    let pairing = Arc::new(PairingManager::load_or_create(&dir, "Test-PC").unwrap());
    let token = pairing.identity().token.clone();
    let repo = Arc::new(ModelRepository::open(config.repo.path.clone()).unwrap());
    let downloads = DownloadManager::new(repo.clone(), config.repo.max_size_gb).unwrap();
    let app = build_router(AppState {
        config: Arc::new(config),
        repo,
        registry: Arc::new(Mutex::new(
            DeviceRegistry::load(dir.join("devices.json")).unwrap(),
        )),
        workers: ConnectionManager::new(),
        scheduler: Arc::new(tokio::sync::Mutex::new(Scheduler::default())),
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

    // Auth is required on every download endpoint.
    let (status, _) = call(&app, "GET", "/control/downloads", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = call(&app, "POST", "/control/downloads/mock-model", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Unknown models cannot be queued or probed.
    let (status, _) = call(&app, "POST", "/control/downloads/nope", Some(&token), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(
        &app,
        "POST",
        "/control/models/nope/sources/probe",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Every source of the model can be probed before downloading it.
    let (status, probe) = call(
        &app,
        "POST",
        "/control/models/mock-model/sources/probe",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{probe}");
    assert_eq!(probe["model_id"], "mock-model");
    assert_eq!(probe["results"][0]["kind"], "local");
    assert_eq!(probe["results"][0]["reachable"], true);

    // A source the manifest does not list is rejected.
    let (status, _) = call(
        &app,
        "POST",
        "/control/downloads/mock-model",
        Some(&token),
        Some(json!({ "source": "http://elsewhere/model.gguf" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Queue the model from the chosen source and watch it finish.
    let (status, started) = call(
        &app,
        "POST",
        "/control/downloads/mock-model",
        Some(&token),
        Some(json!({ "source": dir.join("source.gguf").display().to_string() })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    assert!(started["state"].is_string());

    // Queueing the same model twice is a conflict while it runs.
    let (status, _) = call(
        &app,
        "POST",
        "/control/downloads/mock-model",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let mut finished = None;
    for _ in 0..300 {
        let (status, list) = call(&app, "GET", "/control/downloads", Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        let entry = list["downloads"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["model_id"] == "mock-model")
            .cloned()
            .unwrap();
        match entry["state"].as_str().unwrap() {
            "done" => {
                finished = Some(entry);
                break;
            }
            "failed" => panic!("download failed: {entry}"),
            _ => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
    let finished = finished.expect("download should finish");
    assert_eq!(finished["received_bytes"], bytes.len() as u64);
    assert_eq!(finished["total_bytes"], bytes.len() as u64);

    // A finished download cannot be cancelled.
    let (status, _) = call(
        &app,
        "POST",
        "/control/downloads/mock-model/cancel",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Delete the local cache; the repository entry stays and a second
    // delete is a no-op.
    let model_dir = dir.join("repo").join("models").join("mock-model");
    assert!(model_dir.join("mock.gguf").exists());
    let (status, body) = call(
        &app,
        "DELETE",
        "/control/models/mock-model",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(model_dir.join("manifest.json").exists());
    assert!(!model_dir.join("mock.gguf").exists());
    let (_, all) = call(&app, "GET", "/v1/models?all=true", None, None).await;
    assert!(
        all["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["id"] == "mock-model"),
        "the model must stay in the repository: {all}"
    );
    let (_, downloaded) = call(&app, "GET", "/v1/models?downloaded=true", None, None).await;
    assert!(
        downloaded["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|model| model["id"] != "mock-model"),
        "the cached weights must be gone: {downloaded}"
    );
    let (status, _) = call(
        &app,
        "DELETE",
        "/control/models/mock-model",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    std::fs::remove_dir_all(dir).unwrap();
}
