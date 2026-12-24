//! `tower` / `tower-http` middleware behavior on the assembled HTTP router:
//! request IDs, CORS headers, gzip compression rules and Range safety.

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
    api::build_router,
    config::{RepoConfig, RouterConfig},
    control::{
        access::api_keys::ApiKeyStore, access::pairing::PairingManager,
        models::downloader::DownloadManager, models::repo::ModelRepository,
        nodes::registry::DeviceRegistry, nodes::scheduler::Scheduler,
        nodes::worker_link::ConnectionManager,
    },
    conversations::store::SessionStore,
    state::AppState,
};
use serde_json::{Value, json};
use tower::ServiceExt as _;

async fn state_with_large_model_list(dir: &Path) -> AppState {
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
    for idx in 0..8 {
        let id = format!("mock-model-{idx}");
        let model_dir = config.repo.path.join("models").join(&id);
        std::fs::create_dir_all(&model_dir).unwrap();
        let manifest = json!({
            "id": id,
            "display_name": format!("Mock Model {idx} {}", "x".repeat(200)),
            "file": "mock.gguf",
            "size_bytes": 4096,
            "sha256": "a".repeat(64),
            "n_ctx_max": 4096,
            "sources": [{ "kind": "local", "url": "file:///tmp/mock.gguf" }]
        });
        std::fs::write(
            model_dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        std::fs::write(model_dir.join("mock.gguf"), vec![b'a'; 4096]).unwrap();
    }

    let repo = Arc::new(ModelRepository::open(config.repo.path.clone()).unwrap());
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
        api_keys: Arc::new(ApiKeyStore::in_memory()),
        sessions: Arc::new(SessionStore::open_in_memory().await.unwrap()),
        kb: Arc::new(bicycle_kb::KbStore::open_in_memory().await.unwrap()),
        runtimes: Default::default(),
        downloads,
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-http-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn get(app: &Router, uri: &str, headers: &[(&str, &str)]) -> axum::response::Response {
    let mut builder = Request::builder().method("GET").uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    app.clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn request_id_is_generated_preserved_and_exposed() {
    let dir = temp_dir("request-id");
    let app = build_router(state_with_large_model_list(&dir).await);

    let response = get(&app, "/healthz", &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let generated = response.headers().get("x-request-id").expect("request id");
    assert!(!generated.is_empty());

    let response = get(&app, "/healthz", &[("x-request-id", "req-from-client")]).await;
    assert_eq!(
        response.headers().get("x-request-id").unwrap(),
        "req-from-client"
    );

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn configured_cors_allows_and_exposes_request_and_range_headers() {
    let dir = temp_dir("cors");
    let mut app_state = state_with_large_model_list(&dir).await;
    Arc::get_mut(&mut app_state.config)
        .unwrap()
        .api
        .allowed_origins = vec!["https://console.example".into()];
    let app = build_router(app_state);

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("OPTIONS")
                .uri("/v1/models")
                .header(header::ORIGIN, "https://console.example")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                .header(
                    header::ACCESS_CONTROL_REQUEST_HEADERS,
                    "x-request-id, authorization, x-api-key, x-stainless-lang, x-stainless-package-version, anthropic-dangerous-direct-browser-access",
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let allow_headers = response
        .headers()
        .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    assert!(allow_headers.contains("x-request-id"), "{allow_headers}");
    assert!(
        allow_headers.contains("x-stainless-lang"),
        "{allow_headers}"
    );
    assert!(
        allow_headers.contains("x-stainless-package-version"),
        "{allow_headers}"
    );

    let response = get(&app, "/healthz", &[("origin", "https://console.example")]).await;
    let expose = response
        .headers()
        .get(header::ACCESS_CONTROL_EXPOSE_HEADERS)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    assert!(expose.contains("x-request-id"), "{expose}");
    assert!(expose.contains("content-range"), "{expose}");
    assert_eq!(
        response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .unwrap(),
        "https://console.example"
    );

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn gzip_compresses_large_json_but_never_ranges_or_sse() {
    let dir = temp_dir("compression");
    let app_state = state_with_large_model_list(&dir).await;
    let token = app_state.pairing.identity().token.clone();
    let app = build_router(app_state);

    // Large JSON list compresses when the client advertises gzip...
    let compressed = get(&app, "/v1/models?all=true", &[("accept-encoding", "gzip")]).await;
    assert_eq!(compressed.status(), StatusCode::OK);
    assert_eq!(
        compressed
            .headers()
            .get(header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok()),
        Some("gzip")
    );
    let compressed_bytes = axum::body::to_bytes(compressed.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&compressed_bytes[..2], &[0x1f, 0x8b]);

    // ...and stays plain when it does not.
    let plain = get(&app, "/v1/models?all=true", &[]).await;
    assert!(plain.headers().get(header::CONTENT_ENCODING).is_none());
    let plain_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(plain.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(plain_json["data"].as_array().unwrap().len(), 8);

    // Model file downloads and HTTP Range responses are never compressed.
    let range = get(
        &app,
        "/models/mock-model-0/mock.gguf",
        &[("range", "bytes=0-1023"), ("accept-encoding", "gzip")],
    )
    .await;
    assert_eq!(range.status(), StatusCode::PARTIAL_CONTENT);
    assert!(range.headers().get(header::CONTENT_ENCODING).is_none());
    assert_eq!(
        range.headers().get(header::CONTENT_RANGE).unwrap(),
        "bytes 0-1023/4096"
    );
    let range_bytes = axum::body::to_bytes(range.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(range_bytes.len(), 1024);

    // SSE streams stay uncompressed too.
    let sse = get(
        &app,
        "/control/downloads/events",
        &[
            ("authorization", &format!("Bearer {token}")),
            ("accept-encoding", "gzip"),
        ],
    )
    .await;
    assert_eq!(sse.status(), StatusCode::OK);
    assert!(
        sse.headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    assert!(sse.headers().get(header::CONTENT_ENCODING).is_none());

    std::fs::remove_dir_all(dir).unwrap();
}
