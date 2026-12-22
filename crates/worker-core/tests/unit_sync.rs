//! Unit tests extracted from `src/` module `sync`.
//! Source module: `sync`

use bicycle_protocol::v1::ModelInfo;
use bicycle_protocol::v1::{DeviceStatus, SyncPhase, SyncProgress, SyncRequest, worker_message};
use bicycle_worker_core::store::ModelStore;
use bicycle_worker_core::sync::is_plain_model_file;
use bicycle_worker_core::sync::sync_model;
use bicycle_worker_core::sync::*;
use sha2::Digest;
use sha2::Sha256;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;

#[test]
fn model_file_names_must_be_plain_gguf() {
    assert!(is_plain_model_file("qwen2.5-7b-q4_k_m.gguf"));
    assert!(!is_plain_model_file(""));
    assert!(!is_plain_model_file(".gguf"));
    assert!(!is_plain_model_file("model.bin"));
    assert!(!is_plain_model_file("../evil.gguf"));
    assert!(!is_plain_model_file("dir/model.gguf"));
    assert!(!is_plain_model_file("dir\\model.gguf"));
    assert!(!is_plain_model_file("C:model.gguf"));
}

#[tokio::test]
async fn sync_rejects_a_traversal_id_before_touching_disk() {
    let dir = std::env::temp_dir().join(format!("bicycle-sync-escape-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let root = dir.join("models");
    let store = Arc::new(StdMutex::new(
        ModelStore::open(root.clone(), 1 << 30).unwrap(),
    ));
    let installed = Arc::new(StdMutex::new(Vec::new()));
    let (out_tx, _out_rx) = mpsc::channel(8);
    let cancel = CancellationToken::new();
    let request = SyncRequest {
        model: Some(ModelInfo {
            id: "../../escape".into(),
            file: "x.gguf".into(),
            size_bytes: 4,
            sha256: "0".repeat(64),
            ..ModelInfo::default()
        }),
        ..SyncRequest::default()
    };

    let escaped = root.join("../../escape");
    assert!(!escaped.exists());
    let mut seq = 0;
    let err = sync_model(
        &request,
        &store,
        &installed,
        &cancel,
        &out_tx,
        &ProgressSink::default(),
        "req",
        &mut seq,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, SyncFailure::Failed(_)));
    assert!(
        !escaped.exists(),
        "nothing may be written outside the model root"
    );

    std::fs::remove_dir_all(dir).unwrap();
}

// ------------------------------------------------------------------
// End-to-end sync paths over a local HTTP server
// ------------------------------------------------------------------

fn sync_temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "bicycle-sync-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn guess_sha(body: &[u8]) -> String {
    hex::encode(&Sha256::digest(body))
}

fn sync_request(id: &str, file: &str, body: &[u8], url: String) -> SyncRequest {
    SyncRequest {
        model: Some(ModelInfo {
            id: id.into(),
            display_name: id.into(),
            file: file.into(),
            size_bytes: body.len() as u64,
            sha256: guess_sha(body),
            ..ModelInfo::default()
        }),
        download_url: url,
        ..SyncRequest::default()
    }
}

/// Minimal HTTP file server honoring `Range`; records the requested
/// offsets and the `Authorization` header (one entry per request) for
/// resume and token-leak assertions.
async fn spawn_file_server(
    body: Vec<u8>,
) -> (
    SocketAddr,
    Arc<StdMutex<Vec<Option<u64>>>>,
    Arc<StdMutex<Vec<Option<String>>>>,
    CancellationToken,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let ranges = Arc::new(StdMutex::new(Vec::new()));
    let auths = Arc::new(StdMutex::new(Vec::new()));
    let stop = CancellationToken::new();
    let token = stop.clone();
    let body = Arc::new(body);
    let seen = ranges.clone();
    let seen_auth = auths.clone();
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = token.cancelled() => break,
                accepted = listener.accept() => accepted,
            };
            let Ok((mut stream, _)) = accepted else { break };
            let body = body.clone();
            let seen = seen.clone();
            let seen_auth = seen_auth.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};

                let mut buf = vec![0u8; 8192];
                let mut filled = 0;
                while filled < buf.len() && !buf[..filled].windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = match stream.read(&mut buf[filled..]).await {
                        Ok(n) => n,
                        Err(_) => return,
                    };
                    if n == 0 {
                        return;
                    }
                    filled += n;
                }
                let head = String::from_utf8_lossy(&buf[..filled]).to_string();
                let header = |wanted: &str| {
                    head.lines().find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case(wanted)
                            .then(|| value.trim().to_owned())
                    })
                };
                let start = header("range").and_then(|value| {
                    value
                        .strip_prefix("bytes=")?
                        .trim_end_matches('-')
                        .parse::<usize>()
                        .ok()
                });
                seen.lock()
                    .expect("ranges poisoned")
                    .push(start.map(|s| s as u64));
                seen_auth
                    .lock()
                    .expect("auths poisoned")
                    .push(header("authorization"));
                let (status, slice, range_header) = match start {
                    Some(start) if start < body.len() => (
                        "206 Partial Content",
                        &body[start..],
                        format!(
                            "Content-Range: bytes {start}-{}/{}\r\n",
                            body.len() - 1,
                            body.len()
                        ),
                    ),
                    _ => ("200 OK", &body[..], String::new()),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{range_header}Connection: close\r\n\r\n",
                    slice.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(slice).await;
            });
        }
    });
    (addr, ranges, auths, stop)
}

/// Run a sync and collect the progress frames it reported.
async fn run_and_collect(
    request: SyncRequest,
    store: Arc<StdMutex<ModelStore>>,
    installed: Arc<StdMutex<Vec<String>>>,
    cancel: CancellationToken,
) -> Vec<SyncProgress> {
    let (tx, mut rx) = mpsc::channel(64);
    run_sync(
        "req-1".into(),
        request,
        store,
        installed,
        cancel,
        tx,
        ProgressSink::default(),
        DeviceStatus::default(),
    )
    .await;
    let mut progresses = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        if let Some(worker_message::Body::SyncProgress(progress)) = frame.body {
            progresses.push(progress);
        }
    }
    progresses
}

fn phase(progress: &SyncProgress) -> SyncPhase {
    SyncPhase::try_from(progress.phase).unwrap()
}

#[tokio::test]
async fn sync_downloads_and_installs_a_model() {
    use bicycle_protocol::state::DiskState;

    let body: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
    let (addr, _, auths, stop) = spawn_file_server(body.clone()).await;
    let dir = sync_temp_dir("ok");
    let store = Arc::new(StdMutex::new(
        ModelStore::open(dir.join("models"), 1 << 30).unwrap(),
    ));
    let installed = Arc::new(StdMutex::new(Vec::new()));
    let url = format!("http://{addr}/demo/demo.gguf");
    let mut request = sync_request("demo", "demo.gguf", &body, url.clone());
    request.download_token = "device-secret".into();

    let progresses = run_and_collect(
        request,
        store.clone(),
        installed.clone(),
        CancellationToken::new(),
    )
    .await;

    assert_eq!(phase(progresses.last().unwrap()), SyncPhase::Done);
    assert!(
        progresses.iter().all(|progress| progress.url == url),
        "every progress frame reports the URL the bytes come from"
    );
    assert_eq!(
        std::fs::read(dir.join("models/demo/demo.gguf")).unwrap(),
        body
    );
    assert!(
        store
            .lock()
            .unwrap()
            .get("demo")
            .is_some_and(|record| record.state == DiskState::Present)
    );
    assert_eq!(*installed.lock().unwrap(), vec!["demo".to_owned()]);
    assert_eq!(
        *auths.lock().unwrap(),
        vec![Some("Bearer device-secret".to_owned())],
        "the router URL receives the device token"
    );

    stop.cancel();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn sync_falls_back_to_mirrors_without_leaking_the_token() {
    let body: Vec<u8> = (0..8_000u32).map(|i| (i % 251) as u8).collect();
    let (addr, _, auths, stop) = spawn_file_server(body.clone()).await;
    let dir = sync_temp_dir("mirror");
    let store = Arc::new(StdMutex::new(
        ModelStore::open(dir.join("models"), 1 << 30).unwrap(),
    ));
    let installed = Arc::new(StdMutex::new(Vec::new()));
    let mut request = sync_request(
        "demo",
        "demo.gguf",
        &body,
        "http://127.0.0.1:1/unreachable".to_owned(),
    );
    request.download_token = "device-secret".into();
    request.mirror_urls = vec![format!("http://{addr}/demo/demo.gguf")];

    let progresses = run_and_collect(request, store, installed, CancellationToken::new()).await;

    assert_eq!(phase(progresses.last().unwrap()), SyncPhase::Done);
    assert_eq!(
        std::fs::read(dir.join("models/demo/demo.gguf")).unwrap(),
        body
    );
    assert_eq!(
        *auths.lock().unwrap(),
        vec![None],
        "the device token must never be sent to an external mirror"
    );

    stop.cancel();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn sync_resumes_a_partial_file_with_range() {
    let body: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
    let (addr, ranges, _, stop) = spawn_file_server(body.clone()).await;
    let dir = sync_temp_dir("resume");
    let models = dir.join("models");
    std::fs::create_dir_all(models.join("demo")).unwrap();
    std::fs::write(models.join("demo/demo.gguf.part"), &body[..7_000]).unwrap();
    let store = Arc::new(StdMutex::new(ModelStore::open(models, 1 << 30).unwrap()));
    let installed = Arc::new(StdMutex::new(Vec::new()));
    let request = sync_request(
        "demo",
        "demo.gguf",
        &body,
        format!("http://{addr}/demo/demo.gguf"),
    );

    let progresses = run_and_collect(request, store, installed, CancellationToken::new()).await;

    assert_eq!(phase(progresses.last().unwrap()), SyncPhase::Done);
    assert_eq!(
        std::fs::read(dir.join("models/demo/demo.gguf")).unwrap(),
        body
    );
    assert_eq!(
        *ranges.lock().unwrap(),
        vec![Some(7_000)],
        "the worker resumes instead of downloading from zero"
    );

    stop.cancel();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn sync_rejects_a_sha_mismatch_and_drops_the_part() {
    use bicycle_protocol::state::DiskState;

    let body: Vec<u8> = (0..5_000u32).map(|i| (i % 251) as u8).collect();
    let (addr, _, _, stop) = spawn_file_server(body.clone()).await;
    let dir = sync_temp_dir("sha");
    let store = Arc::new(StdMutex::new(
        ModelStore::open(dir.join("models"), 1 << 30).unwrap(),
    ));
    let installed = Arc::new(StdMutex::new(Vec::new()));
    let mut request = sync_request(
        "demo",
        "demo.gguf",
        &body,
        format!("http://{addr}/demo/demo.gguf"),
    );
    // The router advertises a different file.
    request.model.as_mut().unwrap().sha256 = guess_sha(b"not the body");

    let progresses = run_and_collect(
        request,
        store.clone(),
        installed.clone(),
        CancellationToken::new(),
    )
    .await;

    let last = progresses.last().unwrap();
    assert_eq!(phase(last), SyncPhase::Failed);
    assert!(last.error.contains("sha256 mismatch"), "{}", last.error);
    assert!(!dir.join("models/demo/demo.gguf").exists());
    assert!(!dir.join("models/demo/demo.gguf.part").exists());
    assert!(
        store
            .lock()
            .unwrap()
            .get("demo")
            .is_some_and(|record| record.state == DiskState::Failed)
    );
    assert!(installed.lock().unwrap().is_empty());

    stop.cancel();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn sync_evicts_lru_models_when_the_quota_is_tight() {
    let first: Vec<u8> = vec![1u8; 600];
    let second: Vec<u8> = vec![2u8; 600];
    let (addr, _, _, stop) = spawn_file_server(first.clone()).await;
    let dir = sync_temp_dir("quota");
    let store = Arc::new(StdMutex::new(
        ModelStore::open(dir.join("models"), 1_000).unwrap(),
    ));
    let installed = Arc::new(StdMutex::new(Vec::new()));

    let request = sync_request(
        "first",
        "first.gguf",
        &first,
        format!("http://{addr}/first/first.gguf"),
    );
    let progresses = run_and_collect(
        request,
        store.clone(),
        installed.clone(),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(phase(progresses.last().unwrap()), SyncPhase::Done);
    assert!(dir.join("models/first").exists());

    // A second model only fits after the first one is evicted.
    let (addr2, _, _, stop2) = spawn_file_server(second.clone()).await;
    let request = sync_request(
        "second",
        "second.gguf",
        &second,
        format!("http://{addr2}/second/second.gguf"),
    );
    let progresses = run_and_collect(
        request,
        store.clone(),
        installed.clone(),
        CancellationToken::new(),
    )
    .await;
    let last = progresses.last().unwrap();
    assert_eq!(phase(last), SyncPhase::Done);
    assert_eq!(last.evicted_models, vec!["first".to_owned()]);
    assert!(
        !dir.join("models/first").exists(),
        "evicted files are deleted"
    );
    assert!(dir.join("models/second").exists());
    assert_eq!(store.lock().unwrap().get("first").map(|r| r.state), None);

    stop.cancel();
    stop2.cancel();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn cancelled_sync_releases_the_store_record() {
    use bicycle_protocol::state::DiskState;

    let body = vec![7u8; 1_000];
    let (addr, _, _, stop) = spawn_file_server(body.clone()).await;
    let dir = sync_temp_dir("cancel");
    let store = Arc::new(StdMutex::new(
        ModelStore::open(dir.join("models"), 1 << 30).unwrap(),
    ));
    let installed = Arc::new(StdMutex::new(Vec::new()));
    let request = sync_request(
        "demo",
        "demo.gguf",
        &body,
        format!("http://{addr}/demo/demo.gguf"),
    );
    let cancel = CancellationToken::new();
    cancel.cancel();

    let progresses = run_and_collect(request, store.clone(), installed, cancel).await;

    let last = progresses.last().unwrap();
    assert_eq!(phase(last), SyncPhase::Failed);
    assert_eq!(last.error, "cancelled");
    assert!(
        store
            .lock()
            .unwrap()
            .get("demo")
            .is_some_and(|record| record.state == DiskState::Failed),
        "a cancelled sync must not stay Syncing"
    );

    stop.cancel();
    let _ = std::fs::remove_dir_all(dir);
}
