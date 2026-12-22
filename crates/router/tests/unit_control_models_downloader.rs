//! Unit tests extracted from `src/` module `control::models::downloader`.
//! Source module: `control::models::downloader`

use axum::{
    Router,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use bicycle_protocol::manifest::{ModelManifest, ModelSource, SourceKind};
use bicycle_router::control::models::downloader::*;
use bicycle_router::control::models::repo::ModelRepository;
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use std::time::UNIX_EPOCH;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, SystemTime},
};
use tokio::io::AsyncWriteExt;

use tokio::sync::mpsc;
use tokio_stream::{StreamExt as _, wrappers::ReceiverStream};

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-downloader-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(&Sha256::digest(bytes))
}

fn manifest(id: &str, file: &str, bytes: &[u8], sources: Vec<ModelSource>) -> ModelManifest {
    ModelManifest {
        id: id.into(),
        display_name: "Demo".into(),
        family: None,
        params_b: None,
        quant: Some("Q4_K_M".into()),
        file: file.into(),
        size_bytes: bytes.len() as u64,
        sha256: sha256(bytes),
        n_ctx_max: 4096,
        n_ctx_default: None,
        chat_template: None,
        mmproj: None,
        min_ram_mb: None,
        min_free_disk_mb: None,
        llama_cpp_min_build: None,
        license: None,
        logo: None,
        sources,
    }
}

fn local_source(path: &Path) -> ModelSource {
    ModelSource {
        kind: SourceKind::Local,
        url: path.display().to_string(),
        priority: 0,
    }
}

fn open_manager(dir: &Path) -> DownloadManager {
    let repo = Arc::new(ModelRepository::open(dir.join("repo")).unwrap());
    DownloadManager::new(repo, 10).unwrap()
}

async fn wait_for(
    manager: &DownloadManager,
    id: &str,
    done: impl Fn(DownloadState) -> bool,
) -> DownloadSnapshot {
    for _ in 0..500 {
        if let Some(snapshot) = manager.get(id)
            && done(snapshot.state)
        {
            return snapshot;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("download {id} did not settle: {:?}", manager.get(id));
}

fn content(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 251) as u8).collect()
}

#[tokio::test]
async fn local_source_downloads_and_verifies() {
    let dir = temp_dir("local");
    let bytes = content(300_000);
    let src = dir.join("model.gguf");
    std::fs::write(&src, &bytes).unwrap();

    let manager = open_manager(&dir);
    let manifest = manifest("demo", "demo.gguf", &bytes, vec![local_source(&src)]);
    let initial = manager.start(manifest).unwrap();
    assert_eq!(initial.state, DownloadState::Queued);

    let done = wait_for(&manager, "demo", |s| !s.is_active()).await;
    assert_eq!(done.state, DownloadState::Done, "{done:?}");
    assert_eq!(done.received_bytes, bytes.len() as u64);

    let model_dir = dir.join("repo").join("models").join("demo");
    assert_eq!(std::fs::read(model_dir.join("demo.gguf")).unwrap(), bytes);
    assert!(!model_dir.join("demo.gguf.part").exists());
    assert!(model_dir.join(VERIFIED_MARKER).exists());
    assert!(manager.usage_bytes() >= bytes.len() as u64);

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn local_directories_are_preferred_over_the_network() {
    let dir = temp_dir("local-dir");
    let bytes = content(50_000);
    let local = dir.join("local-mirror");
    std::fs::create_dir_all(local.join("demo")).unwrap();
    std::fs::write(local.join("demo").join("demo.gguf"), &bytes).unwrap();

    // The manifest only knows an unreachable network source.
    let manifest = manifest(
        "demo",
        "demo.gguf",
        &bytes,
        vec![ModelSource {
            kind: SourceKind::Hf,
            url: "http://127.0.0.1:1/unreachable.gguf".into(),
            priority: 0,
        }],
    );
    let manager = open_manager(&dir).with_local_dirs(vec![local]);
    manager.start(manifest).unwrap();
    let done = wait_for(&manager, "demo", |s| !s.is_active()).await;
    assert_eq!(done.state, DownloadState::Done, "{done:?}");
    assert_eq!(
        std::fs::read(dir.join("repo/models/demo/demo.gguf")).unwrap(),
        bytes
    );

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn resumes_from_partial_file() {
    let dir = temp_dir("resume");
    let bytes = content(200_000);
    let src = dir.join("model.gguf");
    std::fs::write(&src, &bytes).unwrap();

    let manager = open_manager(&dir);
    let model_dir = dir.join("repo").join("models").join("demo");
    std::fs::create_dir_all(&model_dir).unwrap();
    std::fs::write(model_dir.join("demo.gguf.part"), &bytes[..50_000]).unwrap();

    manager
        .start(manifest(
            "demo",
            "demo.gguf",
            &bytes,
            vec![local_source(&src)],
        ))
        .unwrap();
    let done = wait_for(&manager, "demo", |s| !s.is_active()).await;
    assert_eq!(done.state, DownloadState::Done, "{done:?}");
    assert_eq!(std::fs::read(model_dir.join("demo.gguf")).unwrap(), bytes);

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn sha_mismatch_fails_and_drops_part() {
    let dir = temp_dir("mismatch");
    let bytes = content(50_000);
    let src = dir.join("model.gguf");
    std::fs::write(&src, &bytes).unwrap();

    let manager = open_manager(&dir);
    let mut manifest = manifest("demo", "demo.gguf", &bytes, vec![local_source(&src)]);
    manifest.sha256 = "0".repeat(64);
    manager.start(manifest).unwrap();

    let failed = wait_for(&manager, "demo", |s| !s.is_active()).await;
    assert_eq!(failed.state, DownloadState::Failed);
    assert!(failed.error.unwrap().contains("sha256 mismatch"));
    let model_dir = dir.join("repo").join("models").join("demo");
    assert!(!model_dir.join("demo.gguf.part").exists());
    assert!(!model_dir.join("demo.gguf").exists());

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn falls_back_to_the_next_source() {
    let dir = temp_dir("fallback");
    let bytes = content(10_000);
    let src = dir.join("model.gguf");
    std::fs::write(&src, &bytes).unwrap();

    let missing = ModelSource {
        kind: SourceKind::Local,
        url: dir.join("nope.gguf").display().to_string(),
        priority: 0,
    };
    let good = ModelSource {
        kind: SourceKind::Local,
        url: src.display().to_string(),
        priority: 1,
    };

    let manager = open_manager(&dir);
    manager
        .start(manifest("demo", "demo.gguf", &bytes, vec![good, missing]))
        .unwrap();
    let done = wait_for(&manager, "demo", |s| !s.is_active()).await;
    assert_eq!(done.state, DownloadState::Done, "{done:?}");

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn quota_is_enforced() {
    let dir = temp_dir("quota");
    let bytes = content(1024);
    let src = dir.join("model.gguf");
    std::fs::write(&src, &bytes).unwrap();

    let repo = Arc::new(ModelRepository::open(dir.join("repo")).unwrap());
    let manager = DownloadManager::new(repo, 0).unwrap();
    let err = manager
        .start(manifest(
            "demo",
            "demo.gguf",
            &bytes,
            vec![local_source(&src)],
        ))
        .unwrap_err();
    assert!(matches!(err, DownloadError::Quota { .. }));

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn rejects_duplicate_and_present_models() {
    let dir = temp_dir("duplicate");
    let bytes = content(1024);
    let src = dir.join("model.gguf");
    std::fs::write(&src, &bytes).unwrap();

    let manager = open_manager(&dir);
    manager
        .start(manifest(
            "demo",
            "demo.gguf",
            &bytes,
            vec![local_source(&src)],
        ))
        .unwrap();
    let err = manager
        .start(manifest(
            "demo",
            "demo.gguf",
            &bytes,
            vec![local_source(&src)],
        ))
        .unwrap_err();
    assert!(matches!(err, DownloadError::AlreadyActive(_)));

    wait_for(&manager, "demo", |s| !s.is_active()).await;
    let err = manager
        .start(manifest(
            "demo",
            "demo.gguf",
            &bytes,
            vec![local_source(&src)],
        ))
        .unwrap_err();
    assert!(matches!(err, DownloadError::AlreadyPresent(_)));

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn delete_clears_cache_but_keeps_repository_json() {
    let dir = temp_dir("delete");
    let bytes = content(1024);
    let src = dir.join("model.gguf");
    std::fs::write(&src, &bytes).unwrap();
    let manifest = manifest("demo", "demo.gguf", &bytes, vec![local_source(&src)]);

    // The catalog is the repository's source of truth for the model.
    let repo_dir = dir.join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join(bicycle_router::control::models::repo::CATALOG_FILE),
        serde_json::to_string_pretty(&serde_json::json!({ "models": [manifest] })).unwrap(),
    )
    .unwrap();
    let repo = Arc::new(ModelRepository::open(repo_dir.clone()).unwrap());
    repo.load_catalog().unwrap();
    let manager = DownloadManager::new(repo.clone(), 10).unwrap();

    manager.start(manifest).unwrap();
    wait_for(&manager, "demo", |s| !s.is_active()).await;

    let model_dir = repo_dir.join("models").join("demo");
    assert!(model_dir.join("demo.gguf").exists());

    let err = manager
        .delete("demo", &["demo".to_owned()])
        .await
        .unwrap_err();
    assert!(matches!(err, DownloadError::InUse(_)));

    manager.delete("demo", &[]).await.unwrap();

    // Only the cache is gone; the manifest and the catalog entry stay.
    assert!(model_dir.join("manifest.json").exists());
    assert!(!model_dir.join("demo.gguf").exists());
    assert!(!model_dir.join("demo.gguf.part").exists());
    assert!(!model_dir.join(VERIFIED_MARKER).exists());
    assert!(repo.get("demo").is_some());
    assert!(manager.get("demo").is_none());
    let catalog =
        std::fs::read_to_string(repo_dir.join(bicycle_router::control::models::repo::CATALOG_FILE))
            .unwrap();
    assert!(catalog.contains("\"demo\""));

    // The model can be downloaded again from the same repository entry.
    manager.start(repo.get("demo").unwrap()).unwrap();
    let done = wait_for(&manager, "demo", |s| !s.is_active()).await;
    assert_eq!(done.state, DownloadState::Done, "{done:?}");
    manager.delete("demo", &[]).await.unwrap();

    // Deleting a model that has no files is a no-op, not an error.
    manager.delete("missing", &[]).await.unwrap();
    // An id that could escape the repository directory is rejected.
    assert!(matches!(
        manager.delete("../escape", &[]).await,
        Err(DownloadError::InvalidManifest { .. })
    ));

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn local_path_forms() {
    assert_eq!(
        local_path("D:/models/x.gguf").unwrap(),
        PathBuf::from("D:/models/x.gguf")
    );
    assert_eq!(
        local_path("/home/me/x.gguf").unwrap(),
        PathBuf::from("/home/me/x.gguf")
    );
    assert_eq!(local_path("http://pc/x.gguf"), None);
    let file_url = local_path("file:///home/me/x.gguf").unwrap();
    assert!(file_url.ends_with("x.gguf"));
}

#[tokio::test]
async fn records_survive_restart() {
    let dir = temp_dir("records");
    let bytes = content(20_000);
    let src = dir.join("model.gguf");
    std::fs::write(&src, &bytes).unwrap();

    let manager = open_manager(&dir);
    manager
        .start(manifest(
            "demo",
            "demo.gguf",
            &bytes,
            vec![local_source(&src)],
        ))
        .unwrap();
    wait_for(&manager, "demo", |s| !s.is_active()).await;
    assert!(dir.join("repo").join(RECORDS_FILE).exists());
    drop(manager);

    // A fresh manager on the same repository restores the record.
    let restarted = open_manager(&dir);
    let record = restarted.get("demo").expect("finished record restored");
    assert_eq!(record.state, DownloadState::Done);
    assert_eq!(record.received_bytes, bytes.len() as u64);
    assert_eq!(record.total_bytes, bytes.len() as u64);

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn orphan_partials_are_restored_and_resumed() {
    let dir = temp_dir("partial-records");
    let bytes = content(50_000);
    let src = dir.join("model.gguf");
    std::fs::write(&src, &bytes).unwrap();

    // Manifest plus a partial cache, but no records file.
    let repo = Arc::new(ModelRepository::open(dir.join("repo")).unwrap());
    repo.upsert(manifest(
        "demo",
        "demo.gguf",
        &bytes,
        vec![local_source(&src)],
    ));
    let model_dir = dir.join("repo").join("models").join("demo");
    std::fs::create_dir_all(&model_dir).unwrap();
    std::fs::write(model_dir.join("demo.gguf.part"), &bytes[..12_000]).unwrap();

    let manager = DownloadManager::new(repo, 10).unwrap();
    let record = manager.get("demo").expect("orphan partial restored");
    assert_eq!(record.state, DownloadState::Failed);
    assert_eq!(record.received_bytes, 12_000);
    assert!(record.error.unwrap().contains("继续"));

    // Starting the download resumes from the cached bytes.
    manager
        .start(manifest(
            "demo",
            "demo.gguf",
            &bytes,
            vec![local_source(&src)],
        ))
        .unwrap();
    let done = wait_for(&manager, "demo", |s| !s.is_active()).await;
    assert_eq!(done.state, DownloadState::Done, "{done:?}");
    assert_eq!(std::fs::read(model_dir.join("demo.gguf")).unwrap(), bytes);

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn stale_partials_are_cleaned_at_startup() {
    let dir = temp_dir("stale");
    let repo = Arc::new(ModelRepository::open(dir.join("repo")).unwrap());
    let model_dir = dir.join("repo").join("models").join("demo");
    std::fs::create_dir_all(&model_dir).unwrap();
    let part = model_dir.join("demo.gguf.part");
    std::fs::write(&part, b"old").unwrap();
    let old = SystemTime::now() - STALE_PART_AGE - Duration::from_secs(60);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&part)
        .unwrap()
        .set_modified(old)
        .unwrap();

    let _manager = DownloadManager::new(repo, 10).unwrap();
    assert!(!part.exists(), "stale partial cache should be dropped");

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn clear_finished_keeps_the_model_file() {
    let dir = temp_dir("clear");
    let bytes = content(1024);
    let src = dir.join("model.gguf");
    std::fs::write(&src, &bytes).unwrap();

    let manager = open_manager(&dir);
    manager
        .start(manifest(
            "demo",
            "demo.gguf",
            &bytes,
            vec![local_source(&src)],
        ))
        .unwrap();
    wait_for(&manager, "demo", |s| !s.is_active()).await;

    assert_eq!(manager.clear_finished(), 1);
    assert!(manager.get("demo").is_none());
    assert!(
        dir.join("repo")
            .join("models")
            .join("demo")
            .join("demo.gguf")
            .exists()
    );

    std::fs::remove_dir_all(dir).unwrap();
}

// ------------------------------------------------------------------
// HTTP sources
// ------------------------------------------------------------------

#[derive(Clone)]
struct HttpState {
    bytes: Arc<Vec<u8>>,
    /// Delay between chunks, to keep a transfer observable.
    delay: Duration,
    range_requests: Arc<StdMutex<Vec<String>>>,
    /// Answer 200 with the whole file even when a Range is requested.
    ignore_range: bool,
    /// When set, response bodies stay open until the test drops the
    /// senders collected here.
    gate: Option<Arc<StdMutex<Vec<mpsc::Sender<Vec<u8>>>>>>,
}

async fn http_handler(State(state): State<HttpState>, headers: HeaderMap) -> Response {
    let range = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    if let Some(range) = &range {
        state.range_requests.lock().unwrap().push(range.clone());
    }
    let start = if state.ignore_range {
        0
    } else {
        range
            .as_deref()
            .and_then(|r| r.strip_prefix("bytes="))
            .and_then(|r| r.split('-').next())
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0)
    };
    let bytes = state.bytes[start.min(state.bytes.len())..].to_vec();
    let partial = range.is_some() && !state.ignore_range;
    let status = if partial && start < state.bytes.len() {
        StatusCode::PARTIAL_CONTENT
    } else if partial {
        return (StatusCode::RANGE_NOT_SATISFIABLE, "range").into_response();
    } else {
        StatusCode::OK
    };

    if let Some(gate) = &state.gate {
        let (tx, rx) = mpsc::channel::<Vec<u8>>(8);
        gate.lock().unwrap().push(tx);
        let stream = ReceiverStream::new(rx).map(Ok::<_, std::convert::Infallible>);
        return (status, Body::from_stream(stream)).into_response();
    }

    if state.delay.is_zero() {
        return (status, bytes).into_response();
    }
    let (tx, rx) = mpsc::channel::<Vec<u8>>(8);
    let delay = state.delay;
    tokio::spawn(async move {
        for chunk in bytes.chunks(16 * 1024) {
            if tx.send(chunk.to_vec()).await.is_err() {
                return;
            }
            tokio::time::sleep(delay).await;
        }
    });
    let stream = ReceiverStream::new(rx).map(Ok::<_, std::convert::Infallible>);
    (status, Body::from_stream(stream)).into_response()
}

async fn spawn_http(state: HttpState) -> SocketAddr {
    let app = Router::new()
        .route("/model.gguf", get(http_handler))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

fn http_state(bytes: Vec<u8>) -> HttpState {
    HttpState {
        bytes: Arc::new(bytes),
        delay: Duration::ZERO,
        range_requests: Arc::new(StdMutex::new(Vec::new())),
        ignore_range: false,
        gate: None,
    }
}

#[tokio::test]
async fn http_source_resumes_with_range() {
    let dir = temp_dir("http-range");
    let bytes = content(100_000);
    let state = http_state(bytes.clone());
    let ranges = state.range_requests.clone();
    let addr = spawn_http(state).await;
    let url = format!("http://{addr}/model.gguf");

    let manager = open_manager(&dir);
    let model_dir = dir.join("repo").join("models").join("demo");
    std::fs::create_dir_all(&model_dir).unwrap();
    std::fs::write(model_dir.join("demo.gguf.part"), &bytes[..40_000]).unwrap();

    let source = ModelSource {
        kind: SourceKind::Hf,
        url,
        priority: 0,
    };
    manager
        .start(manifest("demo", "demo.gguf", &bytes, vec![source]))
        .unwrap();
    let done = wait_for(&manager, "demo", |s| !s.is_active()).await;
    assert_eq!(done.state, DownloadState::Done, "{done:?}");
    assert_eq!(std::fs::read(model_dir.join("demo.gguf")).unwrap(), bytes);
    assert_eq!(ranges.lock().unwrap().as_slice(), ["bytes=40000-"]);

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn http_source_restarts_when_range_is_ignored() {
    let dir = temp_dir("http-norange");
    let bytes = content(50_000);
    let mut state = http_state(bytes.clone());
    state.ignore_range = true;
    let addr = spawn_http(state).await;
    let url = format!("http://{addr}/model.gguf");

    let manager = open_manager(&dir);
    let model_dir = dir.join("repo").join("models").join("demo");
    std::fs::create_dir_all(&model_dir).unwrap();
    // Garbage prefix: the server answers 200, so it must be discarded.
    std::fs::write(model_dir.join("demo.gguf.part"), vec![0u8; 1000]).unwrap();

    let source = ModelSource {
        kind: SourceKind::Lan,
        url,
        priority: 0,
    };
    manager
        .start(manifest("demo", "demo.gguf", &bytes, vec![source]))
        .unwrap();
    let done = wait_for(&manager, "demo", |s| !s.is_active()).await;
    assert_eq!(done.state, DownloadState::Done, "{done:?}");
    assert_eq!(std::fs::read(model_dir.join("demo.gguf")).unwrap(), bytes);

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn preferred_source_is_tried_first() {
    let dir = temp_dir("preferred");
    let bytes = content(20_000);
    let state_a = http_state(bytes.clone());
    let ranges_a = state_a.range_requests.clone();
    let addr_a = spawn_http(state_a).await;
    let state_b = http_state(bytes.clone());
    let addr_b = spawn_http(state_b).await;
    let url_b = format!("http://{addr_b}/model.gguf");

    let source_a = ModelSource {
        kind: SourceKind::Hf,
        url: format!("http://{addr_a}/model.gguf"),
        priority: 0,
    };
    let source_b = ModelSource {
        kind: SourceKind::Hf,
        url: format!("http://{addr_b}/model.gguf"),
        priority: 1,
    };
    let manifest = manifest("demo", "demo.gguf", &bytes, vec![source_a, source_b]);

    // A source that is not in the manifest is rejected, not silently used.
    let manager = open_manager(&dir);
    let err = manager
        .start_with_source(manifest.clone(), Some("http://elsewhere/model.gguf"))
        .unwrap_err();
    assert!(matches!(err, DownloadError::UnknownSource(_)));

    // The lower-priority source is used first because the caller chose it.
    manager.start_with_source(manifest, Some(&url_b)).unwrap();
    let done = wait_for(&manager, "demo", |s| !s.is_active()).await;
    assert_eq!(done.state, DownloadState::Done, "{done:?}");
    assert_eq!(done.source.as_deref(), Some(url_b.as_str()));
    assert!(
        ranges_a.lock().unwrap().is_empty(),
        "source A must not be touched"
    );

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn probes_every_source_without_downloading() {
    let dir = temp_dir("probe");
    let bytes = content(10_000);
    let local = dir.join("local.gguf");
    std::fs::write(&local, &bytes).unwrap();
    let addr = spawn_http(http_state(bytes.clone())).await;

    let manifest = manifest(
        "demo",
        "demo.gguf",
        &bytes,
        vec![
            ModelSource {
                kind: SourceKind::Hf,
                url: format!("http://{addr}/model.gguf"),
                priority: 0,
            },
            ModelSource {
                kind: SourceKind::Hf,
                url: "http://127.0.0.1:1/unreachable.gguf".into(),
                priority: 1,
            },
            local_source(&local),
            local_source(&dir.join("missing.gguf")),
        ],
    );
    let manager = open_manager(&dir);
    let probes = manager.probe_sources(&manifest).await;
    assert_eq!(probes.len(), 4);
    let probe = |url: &str| {
        probes
            .iter()
            .find(|probe| probe.url == url)
            .unwrap_or_else(|| panic!("no probe for {url}"))
    };
    // The working HTTP source is reachable, the dead one is not.
    let http_url = &manifest.sources[0].url;
    assert!(probe(http_url).reachable, "{:?}", probe(http_url));
    assert_eq!(probe(http_url).status, Some(206));
    let dead_url = &manifest.sources[1].url;
    assert!(!probe(dead_url).reachable, "{:?}", probe(dead_url));
    assert!(probe(dead_url).error.is_some());
    assert!(probe(&local.display().to_string()).reachable);
    assert!(!probe(&dir.join("missing.gguf").display().to_string()).reachable);
    // Nothing was written to the repository.
    assert!(!dir.join("repo/models/demo/demo.gguf").exists());

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn cancel_stops_a_running_download() {
    let dir = temp_dir("cancel");
    let bytes = content(100_000);
    let mut state = http_state(bytes.clone());
    state.gate = Some(Arc::new(StdMutex::new(Vec::new())));
    let gate = state.gate.clone().unwrap();
    let addr = spawn_http(state).await;
    let url = format!("http://{addr}/model.gguf");

    let manager = open_manager(&dir);
    let source = ModelSource {
        kind: SourceKind::Lan,
        url,
        priority: 0,
    };
    manager
        .start(manifest("demo", "demo.gguf", &bytes, vec![source]))
        .unwrap();
    wait_for(&manager, "demo", |s| s == DownloadState::Downloading).await;
    let part = dir
        .join("repo")
        .join("models")
        .join("demo")
        .join("demo.gguf.part");
    for _ in 0..300 {
        if part.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        part.exists(),
        "the transfer should have opened the partial file"
    );

    assert!(manager.cancel("demo").is_some());
    let cancelled = wait_for(&manager, "demo", |s| !s.is_active()).await;
    assert_eq!(cancelled.state, DownloadState::Cancelled);
    assert!(manager.cancel("demo").is_none());
    // The partial file is kept for a later resume.
    assert!(part.exists());
    drop(gate);

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn concurrency_is_capped() {
    let dir = temp_dir("concurrency");
    let bytes = content(10_000);
    let mut state = http_state(bytes.clone());
    state.gate = Some(Arc::new(StdMutex::new(Vec::new())));
    let addr = spawn_http(state).await;

    let manager = open_manager(&dir);
    for id in ["a", "b", "c"] {
        let source = ModelSource {
            kind: SourceKind::Lan,
            url: format!("http://{addr}/model.gguf"),
            priority: 0,
        };
        manager
            .start(manifest(id, "demo.gguf", &bytes, vec![source]))
            .unwrap();
    }

    let running = || {
        manager
            .list()
            .iter()
            .filter(|s| s.state == DownloadState::Downloading)
            .count()
    };
    for _ in 0..300 {
        if running() == MAX_CONCURRENT_DOWNLOADS {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(running(), MAX_CONCURRENT_DOWNLOADS);
    let queued = manager
        .list()
        .iter()
        .filter(|s| s.state == DownloadState::Queued)
        .count();
    assert_eq!(queued, 1);

    for id in ["a", "b", "c"] {
        manager.cancel(id);
    }
    for id in ["a", "b", "c"] {
        wait_for(&manager, id, |s| !s.is_active()).await;
    }

    std::fs::remove_dir_all(dir).unwrap();
}
