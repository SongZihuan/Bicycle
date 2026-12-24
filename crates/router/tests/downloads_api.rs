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
    api::build_router,
    config::{RepoConfig, RouterConfig},
    control::access::pairing::PairingManager,
    control::models::downloader::DownloadManager,
    control::models::repo::ModelRepository,
    control::nodes::registry::DeviceRegistry,
    control::nodes::scheduler::Scheduler,
    control::nodes::worker_link::ConnectionManager,
    conversations::store::SessionStore,
    state::AppState,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt as _;

#[tokio::test]
async fn v1_models_report_and_filter_by_model_type() {
    let dir = temp_dir("model-type-list");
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
    // Legacy manifest without `model_type` defaults to chat.
    write_model(&config.repo.path, "legacy-chat", &dir.join("chat.gguf"));
    write_model(&config.repo.path, "embed-1", &dir.join("embed.gguf"));
    let embed_manifest = config.repo.path.join("models/embed-1/manifest.json");
    let mut embed_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&embed_manifest).unwrap()).unwrap();
    embed_json["model_type"] = json!("embedding");
    std::fs::write(
        &embed_manifest,
        serde_json::to_string_pretty(&embed_json).unwrap(),
    )
    .unwrap();

    let pairing = Arc::new(PairingManager::load_or_create(&dir, "Test-PC").unwrap());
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
        api_keys: Arc::new(bicycle_router::control::access::api_keys::ApiKeyStore::in_memory()),
        sessions: Arc::new(SessionStore::open_in_memory().await.unwrap()),
        kb: std::sync::Arc::new(bicycle_kb::KbStore::open_in_memory().await.unwrap()),
        runtimes: Default::default(),
        downloads,
    });

    let (_, all) = call(&app, "GET", "/v1/models?all=true", None, None).await;
    let items = all["data"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{all}");
    let type_of = |id: &str| {
        items
            .iter()
            .find(|m| m["id"] == id)
            .map(|m| m["model_type"].as_str().unwrap().to_owned())
            .unwrap_or_default()
    };
    assert_eq!(type_of("legacy-chat"), "chat");
    assert_eq!(type_of("embed-1"), "embedding");

    let (_, embeds) = call(
        &app,
        "GET",
        "/v1/models?all=true&model_type=embedding",
        None,
        None,
    )
    .await;
    let embed_items = embeds["data"].as_array().unwrap();
    assert_eq!(embed_items.len(), 1, "{embeds}");
    assert_eq!(embed_items[0]["id"], "embed-1");
    assert_eq!(embed_items[0]["model_type"], "embedding");

    let (_, chats) = call(
        &app,
        "GET",
        "/v1/models?all=true&model_type=chat",
        None,
        None,
    )
    .await;
    let chat_items = chats["data"].as_array().unwrap();
    assert_eq!(chat_items.len(), 1, "{chats}");
    assert_eq!(chat_items[0]["id"], "legacy-chat");

    let (status, one) = call(&app, "GET", "/v1/models/embed-1?all=true", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(one["model_type"], "embedding");

    std::fs::remove_dir_all(dir).unwrap();
}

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
        "sha256": hex::encode(Sha256::digest(&bytes)),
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
        api_keys: Arc::new(bicycle_router::control::access::api_keys::ApiKeyStore::in_memory()),
        sessions: Arc::new(SessionStore::open_in_memory().await.unwrap()),
        kb: std::sync::Arc::new(bicycle_kb::KbStore::open_in_memory().await.unwrap()),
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
