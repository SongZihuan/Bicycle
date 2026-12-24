//! Loopback tests for small-model task routing: `"model": "auto"` is labeled
//! by the classifier model (or the heuristic when it is unreachable), the
//! intent rule picks the model that actually runs the request, and the tool
//! selector can run the first tool before the executor starts.

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex, atomic::AtomicBool},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use bicycle_protocol::{
    config::LoadConfig,
    manifest::{ModelManifest, ModelSource, SourceKind},
};
use bicycle_router::{
    config::{RepoConfig, RouterConfig, RoutingConfig, RoutingRule},
    control::downloader::DownloadManager,
    control::pairing::PairingManager,
    control::registry::DeviceRegistry,
    control::repo::ModelRepository,
    control::scheduler::Scheduler,
    control::worker_link::{ConnectionManager, WorkerLink},
    conversations::store::SessionStore,
    http::{AppState, build_router},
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
        "bicycle-routing-{name}-{}-{nanos}",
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

fn install_repo_model(repo_root: &Path, model: &str) {
    let dir = repo_root.join("models").join(model);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mock.gguf"), b"GGUF").unwrap();
    let manifest = ModelManifest {
        id: model.into(),
        display_name: model.into(),
        family: None,
        params_b: None,
        quant: None,
        file: "mock.gguf".into(),
        size_bytes: 4,
        sha256: "0".repeat(64),
        n_ctx_max: 4096,
        n_ctx_default: None,
        chat_template: None,
        mmproj: None,
        min_ram_mb: None,
        min_free_disk_mb: None,
        llama_cpp_min_build: None,
        license: None,
        logo: None,
        sources: vec![ModelSource {
            kind: SourceKind::Local,
            url: "local".into(),
            priority: 0,
        }],
    };
    manifest.validate().unwrap();
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_string(&manifest).unwrap(),
    )
    .unwrap();
}

/// Engine that replays one scripted reply per generation, delegating loads
/// and embeddings to a [`MockEngine`], and records every prompt it saw.
struct ScriptedEngine {
    replies: VecDeque<String>,
    prompts: Arc<StdMutex<Vec<String>>>,
    inner: MockEngine,
}

impl ScriptedEngine {
    fn new(replies: &[&str]) -> (Self, Arc<StdMutex<Vec<String>>>) {
        let prompts = Arc::new(StdMutex::new(Vec::new()));
        (
            Self {
                replies: replies.iter().map(|reply| (*reply).to_owned()).collect(),
                prompts: prompts.clone(),
                inner: MockEngine::default(),
            },
            prompts,
        )
    }
}

impl Engine for ScriptedEngine {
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
            .map(|message| format!("[{}] {}", message.role, message.content))
            .collect::<Vec<_>>()
            .join("\n");
        self.prompts.lock().unwrap().push(prompt);
        self.inner.reply = vec![
            self.replies
                .pop_front()
                .unwrap_or_else(|| "plain answer".into()),
        ];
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

struct Fixture {
    app: Router,
    control_token: String,
    dir: PathBuf,
}

/// Router + one worker serving both mock models.
async fn fixture(name: &str, engine: Box<dyn Engine>, routing: RoutingConfig) -> Fixture {
    let dir = temp_dir(name);
    let repo_root = dir.join("repo");
    install_repo_model(&repo_root, SLM);
    install_repo_model(&repo_root, BIG);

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
    session_config.installed_models = vec![SLM.into(), BIG.into()];
    let session = Session::new(session_config, engine);
    let _worker = tokio::spawn(session.run());

    wait_for(|| async { connections.is_online("phone-1").await }).await;
    wait_for(|| async {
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
        routing,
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
        api_keys: Arc::new(bicycle_router::control::api_keys::ApiKeyStore::in_memory()),
        sessions: Arc::new(SessionStore::open_in_memory().await.unwrap()),
        mcp: std::sync::Arc::new(bicycle_router::agent::mcp::McpManager::default()),
        audit: std::sync::Arc::new(
            bicycle_router::agent::audit::AuditLog::open_in_memory()
                .await
                .unwrap(),
        ),
        runtimes: Default::default(),
        downloads,
        kb: Arc::new(bicycle_router::kb::KbStore::open_in_memory().await.unwrap()),
    });
    Fixture {
        app,
        control_token,
        dir,
    }
}

fn routing_config(classifier: &str) -> RoutingConfig {
    RoutingConfig {
        enabled: true,
        classifier_model: classifier.into(),
        default_model: BIG.into(),
        rules: vec![RoutingRule {
            intent: "small_talk".into(),
            model: SLM.into(),
            device: None,
        }],
        ..RoutingConfig::default()
    }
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

async fn chat(app: &Router, model: &str, text: &str) -> (StatusCode, Value) {
    call(
        app,
        "POST",
        "/v1/chat/completions",
        Some("test-key"),
        Some(json!({
            "model": model,
            "messages": [{ "role": "user", "content": text }],
            "max_tokens": 32
        })),
    )
    .await
}

fn read_file_tool() -> Value {
    json!([{
        "type": "function",
        "function": {
            "name": "read_file",
            "description": "读取工作区内的一个文件",
            "parameters": {
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }
        }
    }])
}

#[tokio::test]
async fn slm_label_decides_the_model() {
    // "你好" is small talk by the heuristic, but the SLM says tool_use, which
    // has no rule and falls to default_model: the SLM label must win.
    let Fixture { app, dir, .. } = fixture(
        "slm",
        Box::new(MockEngine::new(["tool_use"])),
        routing_config(SLM),
    )
    .await;
    let (status, response) = chat(&app, "auto", "你好").await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["model"], BIG);
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn heuristic_routes_when_the_classifier_is_unreachable() {
    // The classifier is not installed anywhere, so dispatch fails and the
    // keyword heuristic ("你好" -> small_talk) applies the small-model rule.
    let Fixture { app, dir, .. } = fixture(
        "fallback",
        Box::new(MockEngine::new(["tool_use"])),
        routing_config("ghost-model"),
    )
    .await;
    let (status, response) = chat(&app, "auto", "你好").await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["model"], SLM);
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn concrete_models_pass_through() {
    let Fixture { app, dir, .. } = fixture(
        "pinned",
        Box::new(MockEngine::new(["plain answer"])),
        routing_config(SLM),
    )
    .await;
    let (status, response) = chat(&app, BIG, "你好").await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["model"], BIG);
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn auto_is_rejected_when_routing_is_disabled() {
    let Fixture { app, dir, .. } = fixture(
        "disabled",
        Box::new(MockEngine::new(["plain answer"])),
        RoutingConfig {
            enabled: false,
            ..RoutingConfig::default()
        },
    )
    .await;
    let (status, response) = chat(&app, "auto", "你好").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
    assert_eq!(response["error"]["code"], "routing_failed");
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn kb_query_also_routes() {
    let Fixture {
        app,
        control_token,
        dir,
    } = fixture(
        "kb",
        Box::new(MockEngine::new(["tool_use"])),
        routing_config(SLM),
    )
    .await;
    let token = control_token.as_str();

    let (status, collection) = call(
        &app,
        "POST",
        "/control/kb/collections",
        Some(token),
        Some(json!({ "name": "手册", "embedding_model": SLM })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{collection}");
    let collection_id = collection["id"].as_str().unwrap().to_owned();
    let (status, document) = call(
        &app,
        "POST",
        &format!("/control/kb/collections/{collection_id}/documents"),
        Some(token),
        Some(json!({ "name": "员工手册.md", "content": "员工每年享有 10 天带薪年假。" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{document}");

    let (status, response) = call(
        &app,
        "POST",
        "/v1/kb/query",
        Some("test-key"),
        Some(json!({
            "model": "auto",
            "collection_id": collection_id,
            "query": "年假有几天？"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["model"], BIG);
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn slm_selects_the_first_tool_then_the_executor_answers() {
    let (engine, prompts) = ScriptedEngine::new(&[
        // 1. intent classifier
        "tool_use",
        // 2. tool selector
        r#"{"action":"tool","name":"read_file","arguments":{"path":"notes.txt"}}"#,
        // 3. executor, now with the tool result in context
        "notes.txt 里写着年假 10 天。",
    ]);
    let Fixture { app, dir, .. } = fixture("cascade", Box::new(engine), routing_config(SLM)).await;
    std::fs::create_dir_all(dir.join("workspace")).unwrap();
    std::fs::write(dir.join("workspace").join("notes.txt"), "年假 10 天").unwrap();

    let (status, response) = call(
        &app,
        "POST",
        "/v1/chat/completions",
        Some("test-key"),
        Some(json!({
            "model": "auto",
            "messages": [{ "role": "user", "content": "帮我读 notes.txt 然后总结" }],
            "tools": read_file_tool(),
            "auto_execute_tools": true,
            "max_tokens": 64
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(
        response["choices"][0]["message"]["content"],
        "notes.txt 里写着年假 10 天。"
    );

    let prompts = prompts.lock().unwrap();
    assert_eq!(prompts.len(), 3, "{prompts:?}");
    // The executor's prompt already contains the SLM's tool result.
    assert!(
        prompts[2].contains("【工具结果：read_file】"),
        "{}",
        prompts[2]
    );
    assert!(prompts[2].contains("年假 10 天"), "{}", prompts[2]);
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn no_tool_selector_means_the_executor_decides() {
    let (engine, prompts) = ScriptedEngine::new(&["plain answer"]);
    let Fixture { app, dir, .. } = fixture(
        "no-cascade",
        Box::new(engine),
        RoutingConfig {
            enabled: true,
            default_model: BIG.into(),
            ..RoutingConfig::default()
        },
    )
    .await;

    let (status, response) = call(
        &app,
        "POST",
        "/v1/chat/completions",
        Some("test-key"),
        Some(json!({
            "model": "auto",
            "messages": [{ "role": "user", "content": "帮我读 notes.txt" }],
            "tools": read_file_tool(),
            "auto_execute_tools": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["choices"][0]["message"]["content"], "plain answer");
    // No classifier model and no selector: one executor generation only.
    assert_eq!(prompts.lock().unwrap().len(), 1);
    std::fs::remove_dir_all(dir).ok();
}
