//! End-to-end SLM cascade on console sessions (`/control/sessions`):
//! `auto` routes to the SLM first, the deterministic verifier checks its
//! envelope, and only a failed verification escalates execution to the LLM.

use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::AtomicBool,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use bicycle_llm::agent::{profile::AgentInput, store::AgentStore};
use bicycle_protocol::config::LoadConfig;
use bicycle_router::{
    api::build_router,
    config::{RepoConfig, RouterConfig, RoutingConfig},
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
    engine::{
        EmbedInput, EmbedStats, Engine, EngineError, EngineToken, GenStart, GenStats,
        GenerateInput, MockEngine,
    },
    session::{Session, SessionConfig},
};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tokio_stream::wrappers::TcpListenerStream;
use tower::ServiceExt;

const SLM: &str = "slm-model";
const BIG: &str = "big-model";

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-session-cascade-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct RecordingEngine {
    replies: VecDeque<String>,
    calls: Arc<StdMutex<Vec<(String, String)>>>,
    inner: MockEngine,
}

impl Engine for RecordingEngine {
    fn load(&mut self, model_id: &str, config: &LoadConfig) -> Result<(), EngineError> {
        self.inner.load(model_id, config)
    }
    fn unload(&mut self) {
        self.inner.unload();
    }
    fn warmup(&mut self) -> Result<(), EngineError> {
        self.inner.warmup()
    }
    fn generate(
        &mut self,
        input: GenerateInput<'_>,
        abort: &AtomicBool,
        on_start: &mut dyn FnMut(GenStart),
        on_token: &mut dyn FnMut(EngineToken) -> bool,
    ) -> Result<GenStats, EngineError> {
        let prompt = input
            .messages
            .iter()
            .map(|m| format!("[{}] {}", m.role, m.content))
            .collect::<Vec<_>>()
            .join("\n");
        self.calls
            .lock()
            .unwrap()
            .push((input.model_id.to_owned(), prompt));
        self.inner.reply = vec![self
            .replies
            .pop_front()
            .unwrap_or_else(|| "{\"action\":\"final\",\"content\":\"fallback\"}".to_owned())];
        self.inner.generate(input, abort, on_start, on_token)
    }
    fn embed(
        &mut self,
        input: EmbedInput<'_>,
        abort: &AtomicBool,
    ) -> Result<EmbedStats, EngineError> {
        self.inner.embed(input, abort)
    }
    fn supports_embed(&self) -> bool {
        self.inner.supports_embed()
    }
    fn active_model(&self) -> Option<&str> {
        self.inner.active_model()
    }
}

async fn fixture(name: &str, replies: &[&str]) -> (Router, String, String, PathBuf, Arc<StdMutex<Vec<(String, String)>>>) {
    let dir = temp_dir(name);
    let repo_root = dir.join("repo");
    common::install_repo_model(&repo_root, SLM);
    common::install_repo_model(&repo_root, BIG);

    let pairing = Arc::new(PairingManager::load_or_create(&dir, "Test-PC").unwrap());
    let control_token = pairing.identity().token.clone();
    let pairing_secret = pairing.pairing_secret().0;
    let registry = Arc::new(StdMutex::new(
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

    let calls = Arc::new(StdMutex::new(Vec::new()));
    let engine = RecordingEngine {
        replies: replies.iter().map(|s| (*s).to_owned()).collect(),
        calls: Arc::clone(&calls),
        inner: MockEngine::default(),
    };
    let mut session_config = SessionConfig::new(format!("http://{addr}"), "phone-1", "", "Pixel");
    session_config.pairing_secret = pairing_secret;
    session_config.installed_models = vec![SLM.into(), BIG.into()];
    let session = Session::new(session_config, Box::new(engine));
    let _worker = tokio::spawn(session.run());

    common::wait_for(|| async { connections.is_online("phone-1").await }).await;
    common::wait_for(|| async {
        let scheduler = scheduler.lock().await;
        scheduler
            .worker("phone-1")
            .is_some_and(|worker| worker.can_serve(SLM) && worker.can_serve(BIG))
    })
    .await;

    let config = RouterConfig {
        data_dir: dir.clone(),
        repo: RepoConfig {
            path: repo_root,
            max_size_gb: 1,
            local_dirs: Vec::new(),
        },
        routing: RoutingConfig {
            // Cascade is enabled purely by slm_model + escalation_model,
            // independently of static intent-rule routing (`enabled`).
            enabled: false,
            slm_model: SLM.to_owned(),
            escalation_model: BIG.to_owned(),
            ..RoutingConfig::default()
        },
        ..RouterConfig::default()
    };
    let repo = Arc::new(ModelRepository::open(dir.join("repo")).unwrap());
    let downloads = DownloadManager::new(repo.clone(), 1).unwrap();
    let sessions = Arc::new(SessionStore::open_in_memory().await.unwrap());

    // Profile with tool rounds enabled so the agent runs the envelope loop.
    let profile = AgentStore::new(sessions.pool())
        .create(AgentInput {
            name: Some("工具助手".to_owned()),
            max_tool_rounds: Some(4),
            allowed_tools: Some(vec!["*".to_owned()]),
            ..AgentInput::default()
        })
        .await
        .unwrap();
    let profile_id = profile.id.clone();

    let app = build_router(AppState {
        config: Arc::new(config),
        repo,
        registry,
        workers: connections,
        scheduler,
        pairing,
        api_keys: Arc::new(bicycle_router::control::access::api_keys::ApiKeyStore::in_memory()),
        sessions,
        runtimes: Default::default(),
        downloads,
        kb: Arc::new(bicycle_kb::KbStore::open_in_memory().await.unwrap()),
    });
    (app, control_token, profile_id, dir, calls)
}

mod common;

async fn authed_json(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    let body = match body {
        Some(v) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&v).unwrap())
        }
        None => Body::empty(),
    };
    let resp = app.clone().oneshot(builder.body(body).unwrap()).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let val = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, val)
}

async fn create_tool_session(app: &Router, token: &str, profile_id: &str) -> String {
    let (status, session) = authed_json(
        app,
        "POST",
        "/control/sessions",
        token,
        Some(json!({"model_id": "auto", "agent_id": profile_id})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{session}");
    session["id"].as_str().unwrap().to_owned()
}

async fn stream_message(app: &Router, token: &str, id: &str) -> String {
    let request = Request::builder()
        .method("POST")
        .uri(format!("/control/sessions/{id}/messages"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({"content": "帮我看看工作区里有什么文件"})).unwrap(),
        ))
        .unwrap();
    let resp = app.clone().oneshot(request).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn broken_slm_envelope_escalates_to_llm_and_persists_clean_answer() {
    let (app, token, profile_id, dir, calls) = fixture(
        "escalate",
        &[
            "{\"action\":\"final\",\"content\":\"坏草稿",
            "{\"action\":\"final\",\"content\":\"依然未闭合",
            "{\"action\":\"final\",\"content\":\"LLM 给出的最终可靠答案\"}",
        ],
    )
    .await;
    let session_id = create_tool_session(&app, &token, &profile_id).await;
    let sse = stream_message(&app, &token, &session_id).await;

    assert!(sse.contains("\"type\":\"escalating\""), "{sse}");
    assert!(sse.contains("\"from_model\":\"slm-model\""), "{sse}");
    assert!(sse.contains("\"to_model\":\"big-model\""), "{sse}");
    assert!(sse.contains("LLM 给出的最终可靠答案"), "{sse}");
    assert!(!sse.contains("坏草稿"), "rejected draft leaked to SSE: {sse}");
    assert!(sse.contains("\"type\":\"finished\""), "{sse}");

    let recorded = calls.lock().unwrap().clone();
    let models: Vec<&str> = recorded.iter().map(|(m, _)| m.as_str()).collect();
    assert_eq!(models.first().copied(), Some(SLM));
    assert_eq!(models.last().copied(), Some(BIG));

    // Persisted assistant message matches the verified answer and records trace.
    common::wait_for(|| async {
        let (_, detail) = authed_json(&app, "GET", &format!("/control/sessions/{session_id}"), &token, None).await;
        detail["messages"]["messages"]
            .as_array()
            .map(|arr| arr.len() >= 2)
            .unwrap_or(false)
    })
    .await;
    let (_, detail) = authed_json(
        &app,
        "GET",
        &format!("/control/sessions/{session_id}"),
        &token,
        None,
    )
    .await;
    let messages = detail["messages"]["messages"].as_array().unwrap();
    let assistant = messages.iter().find(|m| m["role"] == "assistant").unwrap();
    assert_eq!(assistant["content"], "LLM 给出的最终可靠答案");
    assert!(assistant["tool_trace"].as_str().unwrap_or("").contains("模型升级"));

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn passing_slm_answer_stays_on_slm_without_llm_call() {
    let (app, token, profile_id, dir, calls) = fixture(
        "no-escalate",
        &["{\"action\":\"final\",\"content\":\"小模型一次答对\"}"],
    )
    .await;
    let session_id = create_tool_session(&app, &token, &profile_id).await;
    let sse = stream_message(&app, &token, &session_id).await;

    assert!(!sse.contains("\"type\":\"escalating\""), "{sse}");
    assert!(sse.contains("小模型一次答对"), "{sse}");

    let recorded = calls.lock().unwrap().clone();
    assert!(recorded.iter().all(|(m, _)| m == SLM), "unexpected LLM call: {recorded:?}");

    std::fs::remove_dir_all(&dir).ok();
}
