//! Session lock / persistence isolation for unkeyed (stateless) `/v1` requests
//! vs. explicit-affinity requests, plus local parameter rejections.

mod common;

use axum::{
    body::Body,
    http::{Request, StatusCode},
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
    conversations::service::SessionRuntimes,
    conversations::store::SessionStore,
    state::AppState,
};
use bicycle_worker_core::{
    engine::MockEngine,
    session::{Session, SessionConfig},
};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::Mutex as AsyncMutex;
use tokio_stream::wrappers::TcpListenerStream;
use tower::ServiceExt;

const MODEL: &str = "mock-model";

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-session-isolation-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

struct Fixture {
    app: axum::Router,
    sessions: Arc<SessionStore>,
    runtimes: SessionRuntimes,
    scheduler: Arc<AsyncMutex<Scheduler>>,
    worker: tokio::task::JoinHandle<Result<(), bicycle_worker_core::session::SessionError>>,
    dir: PathBuf,
}

impl Fixture {
    async fn shutdown(self) {
        self.worker.abort();
        let _ = self.worker.await;
        std::fs::remove_dir_all(self.dir).expect("remove temp dir");
    }
}

async fn fixture(name: &str) -> Fixture {
    let dir = temp_dir(name);
    let repo_root = dir.join("repo");
    common::install_repo_model(&repo_root, MODEL);

    let pairing = Arc::new(PairingManager::load_or_create(&dir, "Test-PC").expect("pairing"));
    let pairing_secret = pairing.pairing_secret().0;
    let registry = Arc::new(std::sync::Mutex::new(
        DeviceRegistry::load(dir.join("devices.json")).expect("device registry"),
    ));
    let scheduler = Arc::new(AsyncMutex::new(Scheduler::default()));
    let link = WorkerLink::new(pairing.clone(), registry.clone(), scheduler.clone());
    let connections: ConnectionManager = link.connections.clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind grpc");
    let addr = listener.local_addr().expect("grpc addr");
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(link.into_server())
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
            .expect("grpc server");
    });

    let mut session_config = SessionConfig::new(format!("http://{addr}"), "phone-1", "", "Pixel");
    session_config.pairing_secret = pairing_secret;
    session_config.installed_models = vec![MODEL.into()];
    let session = Session::new(session_config, Box::new(MockEngine::default()));
    let worker = tokio::spawn(session.run());

    common::wait_for(|| async { connections.is_online("phone-1").await }).await;
    common::wait_for(|| async {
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
        ..RouterConfig::default()
    };
    let sessions = Arc::new(SessionStore::open_in_memory().await.expect("session store"));
    let repo = Arc::new(ModelRepository::open(dir.join("repo")).expect("model repo"));
    let downloads = DownloadManager::new(repo.clone(), 1).expect("downloads");
    let state = AppState {
        config: Arc::new(config),
        repo,
        registry,
        workers: connections,
        scheduler: scheduler.clone(),
        pairing,
        api_keys: Arc::new(bicycle_router::control::access::api_keys::ApiKeyStore::in_memory()),
        sessions: sessions.clone(),
        kb: Arc::new(
            bicycle_kb::KbStore::open_in_memory()
                .await
                .expect("kb store"),
        ),
        runtimes: Default::default(),
        downloads,
    };
    let runtimes = state.runtimes.clone();
    let app = build_router(state);
    Fixture {
        app,
        sessions,
        runtimes,
        scheduler,
        worker,
        dir,
    }
}

async fn post(app: &axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
    let response = app.clone().oneshot(request).await.expect("router oneshot");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response bytes");
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({ "non_json": String::from_utf8_lossy(&bytes) }));
    (status, value)
}

#[tokio::test]
async fn stateless_requests_are_not_locked_together_or_persisted() {
    let fixture = fixture("stateless").await;
    // Even while a legacy `"default"` session lock is held, unkeyed requests
    // on every `/v1` endpoint must neither wait on nor fail with `session_busy`.
    let default_guard = fixture
        .runtimes
        .try_lock("default")
        .await
        .expect("default lock free");

    let app = &fixture.app;
    let chat1 = post(
        app,
        "/v1/chat/completions",
        json!({ "model": MODEL, "messages": [{ "role": "user", "content": "hi one" }] }),
    );
    let chat2 = post(
        app,
        "/v1/chat/completions",
        json!({ "model": MODEL, "messages": [{ "role": "user", "content": "hi two" }] }),
    );
    let completions = post(
        app,
        "/v1/completions",
        json!({ "model": MODEL, "prompt": "legacy prompt" }),
    );
    let messages = post(
        app,
        "/v1/messages",
        json!({ "model": MODEL, "max_tokens": 32, "messages": [{ "role": "user", "content": "hi anth" }] }),
    );
    let responses = post(
        app,
        "/v1/responses",
        json!({ "model": MODEL, "input": "hi resp" }),
    );
    let (r1, r2, rc, rm, rr) = tokio::join!(chat1, chat2, completions, messages, responses);
    for (status, body) in [&r1, &r2, &rc, &rm, &rr] {
        assert_eq!(*status, StatusCode::OK, "unexpected error body: {body}");
    }
    drop(default_guard);
    assert_eq!(
        fixture.sessions.list().await.unwrap().len(),
        0,
        "stateless requests must not create session rows"
    );
    assert!(
        fixture.scheduler.lock().await.affinity.is_empty(),
        "stateless requests must not leak scheduler affinity entries"
    );

    // Explicit affinity keys opt into session persistence and history replay.
    let (status, _) = post(
        app,
        "/v1/chat/completions",
        json!({
            "model": MODEL,
            "prompt_cache_key": "ck-1",
            "messages": [{ "role": "user", "content": "hi persistent" }]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fixture.sessions.messages("ck-1").await.unwrap().len(), 2);

    let (status, _) = post(
        app,
        "/v1/messages",
        json!({
            "model": MODEL,
            "max_tokens": 32,
            "metadata": { "user_id": "mu-1" },
            "messages": [{ "role": "user", "content": "hi anth" }]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fixture.sessions.messages("mu-1").await.unwrap().len(), 2);

    // Local `/v1/responses` accepts `background: true` without creating a
    // persisted chat session or leaking scheduler affinity when unkeyed.
    let (status, body) = post(
        app,
        "/v1/responses",
        json!({ "model": MODEL, "input": "hi", "background": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "in_progress");
    assert_eq!(body["background"], true);
    assert!(
        body["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("resp_")),
        "{body}"
    );
    assert_eq!(
        fixture.sessions.list().await.unwrap().len(),
        2,
        "unkeyed background response must not create a session row"
    );
    assert_eq!(
        fixture.scheduler.lock().await.affinity.len(),
        2,
        "unkeyed background response must not leak scheduler affinity"
    );

    // Parameter / block validation on local models.

    let (status, body) = post(
        app,
        "/v1/messages",
        json!({
            "model": MODEL,
            "max_tokens": 32,
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": "what is this" },
                    { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "aGk=" } }
                ]
            }]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("image")
    );

    fixture.shutdown().await;
}

#[tokio::test]
async fn explicit_affinity_requests_queue_and_serialize() {
    let fixture = fixture("queue").await;
    let held = fixture
        .runtimes
        .try_lock("shared-session")
        .await
        .expect("lock free initially");

    // One OpenAI chat and one Anthropic messages request sharing the same
    // affinity string contend on the same session lock and queue for it.
    let chat_task = {
        let app = fixture.app.clone();
        tokio::spawn(async move {
            post(
                &app,
                "/v1/chat/completions",
                json!({
                    "model": MODEL,
                    "prompt_cache_key": "shared-session",
                    "messages": [{ "role": "user", "content": "openai turn" }]
                }),
            )
            .await
        })
    };
    let messages_task = {
        let app = fixture.app.clone();
        tokio::spawn(async move {
            post(
                &app,
                "/v1/messages",
                json!({
                    "model": MODEL,
                    "max_tokens": 32,
                    "metadata": { "user_id": "shared-session" },
                    "messages": [{ "role": "user", "content": "anthropic turn" }]
                }),
            )
            .await
        })
    };

    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    assert!(
        !chat_task.is_finished() && !messages_task.is_finished(),
        "contending affinity requests must queue on the session lock"
    );
    drop(held);

    let (chat_status, chat_body) = chat_task.await.expect("chat task");
    let (msg_status, msg_body) = messages_task.await.expect("messages task");
    assert_eq!(chat_status, StatusCode::OK, "{chat_body}");
    assert_eq!(msg_status, StatusCode::OK, "{msg_body}");

    let stored = fixture
        .sessions
        .messages("shared-session")
        .await
        .expect("read session messages");
    assert_eq!(
        stored.len(),
        4,
        "both turns persisted under the affinity key"
    );
    assert_eq!(
        fixture
            .sessions
            .list()
            .await
            .expect("list sessions")
            .into_iter()
            .filter(|s| s.id == "shared-session")
            .count(),
        1
    );

    fixture.shutdown().await;
}
