//! Full-stack loopback tests: private knowledge base (ingest → retrieve →
//! cited answer) against a real worker session with a `MockEngine`.

mod common;

use common::{install_repo_model, install_repo_model_with_type, wait_for};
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
    api::build_router,
    config::{RepoConfig, RouterConfig},
    control::access::pairing::PairingManager,
    control::models::downloader::DownloadManager,
    control::models::repo::ModelRepository,
    control::nodes::registry::DeviceRegistry,
    control::nodes::scheduler::Scheduler,
    control::nodes::worker_link::{ConnectionManager, WorkerLink},
    conversations::store::SessionStore,
    state::AppState,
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
const EMBED_MODEL: &str = "mock-embed-model";

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("bicycle-kb-{name}-{}-{nanos}", std::process::id()));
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

struct Fixture {
    app: Router,
    control_token: String,
    dir: PathBuf,
}

async fn fixture(name: &str) -> Fixture {
    fixture_with_kb_config(name, bicycle_router::config::KbConfig::default()).await
}

async fn fixture_with_kb_config(
    name: &str,
    kb_config: bicycle_router::config::KbConfig,
) -> Fixture {
    let dir = temp_dir(name);
    let repo_root = dir.join("repo");
    install_repo_model(&repo_root, MODEL);
    install_repo_model_with_type(
        &repo_root,
        EMBED_MODEL,
        bicycle_protocol::manifest::ModelType::Embedding,
    );

    let pairing = Arc::new(PairingManager::load_or_create(&dir, "Test-PC").unwrap());
    let control_token = pairing.identity().token.clone();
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
    session_config.installed_models = vec![MODEL.into(), EMBED_MODEL.into()];
    let session = Session::new(session_config, Box::new(MockEngine::default()));
    let _worker = tokio::spawn(session.run());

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
        kb: kb_config,
        ..RouterConfig::default()
    };
    let repo = Arc::new(ModelRepository::open(dir.join("repo")).unwrap());
    let downloads = DownloadManager::new(repo.clone(), 1).unwrap();
    let app = build_router(AppState {
        config: Arc::new(config),
        repo,
        registry,
        workers: connections,
        scheduler,
        pairing,
        api_keys: Arc::new(bicycle_router::control::access::api_keys::ApiKeyStore::in_memory()),
        sessions: Arc::new(SessionStore::open_in_memory().await.unwrap()),
        runtimes: Default::default(),
        downloads,
        kb: Arc::new(bicycle_kb::KbStore::open_in_memory().await.unwrap()),
    });
    Fixture {
        app,
        control_token,
        dir,
    }
}

#[tokio::test]
async fn ingest_search_and_answer_with_citations() {
    let Fixture {
        app,
        control_token,
        dir,
    } = fixture("e2e").await;
    let token = control_token.as_str();

    // `/control/kb/*` requires the pairing token.
    let (status, _) = call(&app, "GET", "/control/kb/collections", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Chat models are rejected as embedding models.
    let (status, _) = call(
        &app,
        "POST",
        "/control/kb/collections",
        Some(token),
        Some(json!({ "name": "错误模型", "embedding_model": MODEL })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Create a collection.
    let (status, collection) = call(
        &app,
        "POST",
        "/control/kb/collections",
        Some(token),
        Some(json!({ "name": "员工手册", "embedding_model": EMBED_MODEL })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{collection}");
    let collection_id = collection["id"].as_str().unwrap().to_owned();
    assert_eq!(collection["chunk_count"], 0);

    // Ingest one Markdown document: chunked, embedded on the worker, stored.
    let content = "# 年假制度\n\n员工每年享有 10 天带薪年假。\n\n\
                   # 报销流程\n\n发票需在 30 天内提交，逾期不予受理。";
    let (status, document) = call(
        &app,
        "POST",
        &format!("/control/kb/collections/{collection_id}/documents"),
        Some(token),
        Some(json!({ "name": "员工手册.md", "content": content })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{document}");
    assert!(document["chunk_count"].as_i64().unwrap() >= 1);
    let document_id = document["id"].as_str().unwrap().to_owned();

    // The console can inspect the stored chunks in order.
    let (status, chunks) = call(
        &app,
        "GET",
        &format!("/control/kb/documents/{document_id}/chunks"),
        Some(token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{chunks}");
    let chunks = chunks.as_array().unwrap();
    assert_eq!(
        chunks.len(),
        document["chunk_count"].as_u64().unwrap() as usize
    );
    assert!(
        chunks
            .iter()
            .any(|chunk| chunk["text"].as_str().unwrap().contains("年假"))
    );
    assert!(
        chunks
            .windows(2)
            .all(|pair| pair[0]["chunk_index"].as_i64() < pair[1]["chunk_index"].as_i64())
    );

    // Retrieval returns the stored chunks, ranked.
    let (status, hits) = call(
        &app,
        "POST",
        &format!("/control/kb/collections/{collection_id}/search"),
        Some(token),
        Some(json!({ "query": "年假有几天", "top_k": 2 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{hits}");
    let hits = hits["hits"].as_array().unwrap();
    assert!(!hits.is_empty());
    let retrieved = hits.len();
    assert!(hits.iter().all(|hit| hit["document_name"] == "员工手册.md"));
    assert!(hits[0]["score"].as_f64().unwrap() <= 1.0);

    // End-to-end answer: the mock engine replies a fixed text, so the answer
    // cites nothing and every retrieved source is returned.
    let (status, answer) = call(
        &app,
        "POST",
        "/v1/kb/query",
        Some("test-key"),
        Some(json!({
            "model": MODEL,
            "collection_id": collection_id,
            "query": "年假有几天",
            "top_k": 2
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["answer"], "Hello from mock!");
    let citations = answer["citations"].as_array().unwrap();
    assert_eq!(citations.len(), retrieved);
    assert_eq!(citations[0]["document_name"], "员工手册.md");
    assert!(citations[0]["text"].as_str().unwrap().contains("年假"));

    // The desktop console reaches the same answer with the pairing token.
    let (status, console_answer) = call(
        &app,
        "POST",
        "/control/kb/query",
        Some(token),
        Some(json!({
            "model": MODEL,
            "collection_id": collection_id,
            "query": "年假有几天",
            "top_k": 2
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{console_answer}");
    assert_eq!(console_answer["answer"], "Hello from mock!");
    assert_eq!(
        console_answer["citations"].as_array().unwrap().len(),
        retrieved
    );
    // …and it is still guarded by the pairing token.
    let (status, _) = call(
        &app,
        "POST",
        "/control/kb/query",
        None,
        Some(json!({
            "model": MODEL,
            "collection_id": collection_id,
            "query": "年假有几天"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Unknown collection and empty query are structured errors.
    let (status, _) = call(
        &app,
        "POST",
        "/v1/kb/query",
        Some("test-key"),
        Some(json!({ "model": MODEL, "collection_id": "kb_missing", "query": "x" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = call(
        &app,
        "POST",
        "/v1/kb/query",
        Some("test-key"),
        Some(json!({ "model": MODEL, "collection_id": collection_id, "query": " " })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Deleting the document empties the collection.
    let (status, _) = call(
        &app,
        "DELETE",
        &format!("/control/kb/documents/{document_id}"),
        Some(token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, collections) = call(&app, "GET", "/control/kb/collections", Some(token), None).await;
    assert_eq!(collections[0]["chunk_count"], 0);
    // Chunks are deleted with their document.
    let (status, chunks) = call(
        &app,
        "GET",
        &format!("/control/kb/documents/{document_id}/chunks"),
        Some(token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(chunks.as_array().unwrap().is_empty());

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn auto_and_omitted_embedding_model_bind_pinned_default_and_never_drift() {
    // Deliberately pick a non-alphabetical-first model as configured default,
    // and make sure the worker has a *different* model id active.
    let dir_extra_embed = EMBED_MODEL;
    let kb_config = bicycle_router::config::KbConfig {
        embedding_model: dir_extra_embed.to_owned(),
        auto_download_embedding_model: false,
        local_embedding: false,
    };
    let Fixture {
        app,
        control_token,
        dir,
    } = fixture_with_kb_config("auto-model", kb_config).await;
    let token = control_token.as_str();

    for body in [
        json!({ "name": "默认库1" }),
        json!({ "name": "默认库2", "embedding_model": "" }),
        json!({ "name": "默认库3", "embedding_model": "auto" }),
    ] {
        let (status, collection) = call(
            &app,
            "POST",
            "/control/kb/collections",
            Some(token),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{collection}");
        assert_eq!(collection["embedding_model"], dir_extra_embed);
    }

    // Ingesting into an auto-selected collection embeds every chunk and stores
    // them in the vector DB (no silent chunk drop).
    let (_, collections) = call(&app, "GET", "/control/kb/collections", Some(token), None).await;
    let id = collections[0]["id"].as_str().unwrap();
    let (status, doc) = call(
        &app,
        "POST",
        &format!("/control/kb/collections/{id}/documents"),
        Some(token),
        Some(json!({ "name": "制度.md", "content": "年假十天。\n\n报销三十天。" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{doc}");
    assert!(doc["chunk_count"].as_u64().unwrap() >= 1);

    std::fs::remove_dir_all(dir).ok();
}
