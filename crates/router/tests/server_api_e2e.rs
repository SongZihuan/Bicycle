//! End-to-end tests for llama-server-style native endpoints on `bicycle-router`.

mod common;

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex as StdMutex, atomic::AtomicBool},
    time::Duration,
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::IntoResponse,
};
use bicycle_protocol::config::LoadConfig;
use bicycle_router::{
    api::build_router,
    config::{ApiConfig, RepoConfig, RouterConfig, UpstreamKind, UpstreamProvider},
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
use tokio_stream::StreamExt as _;
use tokio_stream::wrappers::TcpListenerStream;
use tower::ServiceExt;

const MODEL: &str = "native-model";
const ALT: &str = "alt-model";
const API_KEY: &str = "native-test-key";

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
                replies: replies.iter().map(|r| (*r).to_owned()).collect(),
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
            .map(|m| format!("[{}] {}", m.role, m.content))
            .collect::<Vec<_>>()
            .join("\n");
        self.prompts.lock().unwrap().push(prompt);
        self.inner.reply = vec![
            self.replies
                .pop_front()
                .unwrap_or_else(|| "fallback".to_owned()),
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
        true
    }

    fn active_model(&self) -> Option<&str> {
        self.inner.active_model()
    }
}

struct Fixture {
    app: Router,
    prompts: Arc<StdMutex<Vec<String>>>,
    dir: std::path::PathBuf,
}

async fn fixture_with_upstreams(name: &str, upstreams: Vec<UpstreamProvider>) -> Fixture {
    fixture_full(
        name,
        upstreams,
        bicycle_router::config::RoutingConfig::default(),
    )
    .await
}

async fn fixture_full(
    name: &str,
    upstreams: Vec<UpstreamProvider>,
    routing: bicycle_router::config::RoutingConfig,
) -> Fixture {
    let dir = common::temp_dir(name);
    let repo_root = dir.join("repo");
    common::install_repo_model(&repo_root, MODEL);
    common::install_repo_model(&repo_root, ALT);
    // Inline chat template on ALT for `/apply-template` manifest resolution.
    let manifest_path = repo_root.join("models").join(ALT).join("manifest.json");
    let mut manifest: Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
    manifest["chat_template"] =
        json!("{% for m in messages %}{{ m.role }}:{{ m.content }}\n{% endfor %}");
    std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();

    let pairing = Arc::new(PairingManager::load_or_create(&dir, "Test-PC").unwrap());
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

    let (engine, prompts) = ScriptedEngine::new(&[
        "First answer second part",
        "Second prompt reply",
        "FIM middle completion",
        "Another completion",
        "Hello native world",
    ]);
    let mut session_config = SessionConfig::new(format!("http://{addr}"), "phone-1", "", "Pixel");
    session_config.pairing_secret = pairing_secret;
    session_config.installed_models = vec![MODEL.into(), ALT.into()];
    let session = Session::new(session_config, Box::new(engine));
    tokio::spawn(session.run());

    wait_for_worker(&connections, &scheduler).await;

    let config = RouterConfig {
        data_dir: dir.clone(),
        repo: RepoConfig {
            path: repo_root.clone(),
            max_size_gb: 1,
            local_dirs: Vec::new(),
        },
        api: ApiConfig {
            key: Some(API_KEY.to_owned()),
            ..ApiConfig::default()
        },
        upstreams,
        routing,
        ..RouterConfig::default()
    };
    let repo = Arc::new(ModelRepository::open(repo_root.clone()).unwrap());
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
    Fixture { app, prompts, dir }
}

async fn wait_for_worker(connections: &ConnectionManager, scheduler: &Arc<AsyncMutex<Scheduler>>) {
    common::wait_for(|| async { connections.is_online("phone-1").await }).await;
    common::wait_for(|| async {
        let scheduler = scheduler.lock().await;
        scheduler
            .worker("phone-1")
            .is_some_and(|w| w.can_serve(MODEL) && w.can_serve(ALT))
    })
    .await;
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, header::HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(key) = key {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {key}"));
    }
    let body = match body {
        Some(value) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&value).unwrap())
        }
        None => Body::empty(),
    };
    let response = app
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 16 * 1024 * 1024)
        .await
        .unwrap();
    (status, headers, bytes.to_vec())
}

async fn call_json(
    app: &Router,
    method: &str,
    uri: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let (status, _headers, bytes) = call(app, method, uri, key, body).await;
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({"raw": String::from_utf8_lossy(&bytes)}));
    (status, value)
}

fn sse_data_events(raw: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(raw)
        .split("\n\n")
        .filter_map(|frame| {
            let data = frame
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .map(|s| s.trim_start())
                .collect::<Vec<_>>()
                .join("\n");
            if data.is_empty() {
                None
            } else {
                serde_json::from_str(&data).ok()
            }
        })
        .collect()
}

#[tokio::test]
async fn health_is_public_and_native_endpoints_require_api_key() {
    let f = fixture_with_upstreams("auth", vec![]).await;

    for path in ["/health", "/v1/health", "/healthz"] {
        let (status, _, bytes) = call(&f.app, "GET", path, None, None).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        if path != "/healthz" {
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap(),
                json!({"status": "ok"})
            );
        }
    }

    for (method, path, body) in [
        ("POST", "/completion", Some(json!({"prompt": "hi"}))),
        ("GET", "/props", None),
        ("GET", "/slots", None),
        ("GET", "/metrics", None),
        ("POST", "/tokenize", Some(json!({"content": "hi"}))),
        ("POST", "/models/load", Some(json!({"model": MODEL}))),
    ] {
        let (status, _, _) = call(&f.app, method, path, None, body.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "unauth {method} {path}");
        let (status, _, _) = call(&f.app, method, path, Some(API_KEY), body).await;
        assert!(
            status != StatusCode::UNAUTHORIZED,
            "auth {method} {path} returned 401"
        );
    }

    // Existing phone manifest list on GET /models was not replaced by the model-router list.
    let (status, _, _) = call(&f.app, "GET", "/models", Some(API_KEY), None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "GET /models keeps phone token auth"
    );
    let (status, body) = call_json(&f.app, "GET", "/v1/models", Some(API_KEY), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["object"], json!("list"));
    let (status, body) = call_json(&f.app, "GET", "/models/status", Some(API_KEY), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["object"], json!("list"));
    assert!(f.dir.exists());
}

#[tokio::test]
async fn native_completion_non_stream_stop_and_response_fields() {
    let f = fixture_with_upstreams("completion", vec![]).await;

    // 1) EOS finish: reply "First answer second part", stop on "second".
    let (status, body) = call_json(
        &f.app,
        "POST",
        "/completion",
        Some(API_KEY),
        Some(json!({
            "prompt": "Once upon a time",
            "model": MODEL,
            "n_predict": 50,
            "stop": ["second"],
            "temperature": 0.2,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["stop"], json!(true));
    assert_eq!(body["content"], json!("First answer "));
    assert_eq!(body["stop_type"], json!("word"));
    assert_eq!(body["stopping_word"], json!("second"));
    assert_eq!(body["model"], json!(MODEL));
    assert_eq!(body["prompt"], json!("Once upon a time"));
    assert_eq!(body["tokens"], json!([]));
    assert!(body["tokens_evaluated"].as_u64().unwrap() > 0);
    assert_eq!(body["generation_settings"]["temperature"], json!(0.2));

    // 2) response_fields filter selects only requested keys.
    let (status, body) = call_json(
        &f.app,
        "POST",
        "/completion",
        Some(API_KEY),
        Some(json!({"prompt": "hi", "model": MODEL, "response_fields": ["content", "stop"]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let keys: Vec<&str> = body
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys.len(), 2, "{body}");

    // The raw prompt was sent through the raw template override (user content exact).
    let prompts = f.prompts.lock().unwrap();
    assert_eq!(prompts[0], "[user] Once upon a time");
    assert_eq!(prompts[1], "[user] hi");
}

#[tokio::test]
async fn native_completion_stream_emits_stop_frames_without_done() {
    let f = fixture_with_upstreams("completion-stream", vec![]).await;
    let (status, headers, bytes) = call(
        &f.app,
        "POST",
        "/completion",
        Some(API_KEY),
        Some(json!({
            "prompt": "stream me",
            "model": MODEL,
            "stream": true,
            "stop": "second",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap().to_str().unwrap(),
        "text/event-stream"
    );
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        !text.contains("[DONE]"),
        "native stream must not emit [DONE]: {text}"
    );
    let events = sse_data_events(&bytes);
    assert!(events.len() >= 2, "{text}");
    assert_eq!(events.last().unwrap()["stop"], json!(true));
    assert_eq!(events.last().unwrap()["stop_type"], json!("word"));
    let joined: String = events
        .iter()
        .filter_map(|e| e["content"].as_str())
        .collect();
    assert_eq!(joined, "First answer ");
}

#[tokio::test]
async fn infill_validates_and_completes_fim_prompt() {
    let f = fixture_with_upstreams("infill", vec![]).await;

    let (status, body) = call_json(
        &f.app,
        "POST",
        "/infill",
        Some(API_KEY),
        Some(json!({"input_suffix": "world"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["type"], json!("invalid_request_error"));
    assert_eq!(body["error"]["code"], json!(400));

    let (status, body) = call_json(
        &f.app,
        "POST",
        "/infill",
        Some(API_KEY),
        Some(json!({
            "model": MODEL,
            "input_prefix": "fn main() { ",
            "input_suffix": " }",
            "prompt": "return",
            "input_extra": [{"filename": "lib.rs", "text": "// helper"}],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["stop"], json!(true));
    assert_eq!(body["content"], json!("First answer second part"));

    let last = f.prompts.lock().unwrap().last().unwrap().clone();
    {
        assert_eq!(
            last.as_str(),
            "[user] <|fim_sep|>lib.rs\n// helper<|fim_prefix|>fn main() { return<|fim_suffix|> }<|fim_middle|>",
            "PSM infill order with prompt placed after prefix"
        );
    }

    // SPM order when `spm_infill: true`.
    let (status, _) = call_json(
        &f.app,
        "POST",
        "/infill",
        Some(API_KEY),
        Some(json!({
            "model": MODEL,
            "input_prefix": "PRE",
            "input_suffix": "SUF",
            "prompt": "HINT",
            "spm_infill": true,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let prompts = f.prompts.lock().unwrap();
    assert_eq!(
        prompts.last().unwrap().as_str(),
        "[user] <|fim_suffix|>SUF<|fim_prefix|>PREHINT<|fim_middle|>"
    );
}

#[tokio::test]
async fn props_slots_metrics_and_lora_and_control() {
    let f = fixture_with_upstreams("props", vec![]).await;

    // Load model via native model-router endpoint.
    let (status, body) = call_json(
        &f.app,
        "POST",
        "/models/load",
        Some(API_KEY),
        Some(json!({"model": MODEL})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], json!(true));

    // Loading an already-running model matches llama-server's error.
    let (status, body) = call_json(
        &f.app,
        "POST",
        "/models/load",
        Some(API_KEY),
        Some(json!({"model": MODEL})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["message"], json!("model is already running"));

    // Unknown model load -> 404 not_found_error.
    let (status, body) = call_json(
        &f.app,
        "POST",
        "/models/load",
        Some(API_KEY),
        Some(json!({"model": "ghost-model"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["type"], json!("not_found_error"));

    // /props reflects loaded model.
    let (status, props) = call_json(&f.app, "GET", "/props", Some(API_KEY), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(props["model_alias"], json!(MODEL));
    assert_eq!(props["default_generation_settings"]["n_ctx"], json!(4096));
    assert_eq!(props["modalities"]["vision"], json!(false));
    assert_eq!(props["is_sleeping"], json!(false));

    let (status, body) = call_json(&f.app, "POST", "/props", Some(API_KEY), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"success": true}));

    // /slots lists the worker's slot.
    let (status, slots) = call_json(&f.app, "GET", "/slots", Some(API_KEY), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(slots.as_array().unwrap().len(), 1);
    assert_eq!(slots[0]["model"], json!(MODEL));
    assert_eq!(slots[0]["is_processing"], json!(false));

    // fail_on_no_slot=1 on a model with no slot -> 503 unavailable_error.
    let (status, err) = call_json(
        &f.app,
        "GET",
        "/slots?fail_on_no_slot=1&model=alt-model",
        Some(API_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(err["error"]["type"], json!("unavailable_error"));

    // Slot actions: bad id/action -> 400; valid action -> 501 not_supported_error.
    let (status, _) = call_json(
        &f.app,
        "POST",
        "/slots/not-a-number?action=save",
        Some(API_KEY),
        Some(json!({"filename": "s.bin"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = call_json(
        &f.app,
        "POST",
        "/slots/0?action=bogus",
        Some(API_KEY),
        Some(json!({"filename": "s.bin"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body) = call_json(
        &f.app,
        "POST",
        "/slots/0?action=save",
        Some(API_KEY),
        Some(json!({"filename": "s.bin"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(body["error"]["type"], json!("not_supported_error"));

    // Prometheus metrics.
    let (status, headers, bytes) = call(&f.app, "GET", "/metrics", Some(API_KEY), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers.get("process-start-time-unix").is_some(),
        "missing Process-Start-Time-Unix"
    );
    let text = String::from_utf8(bytes).unwrap();
    assert!(
        text.contains("# TYPE llamacpp:prompt_tokens_total counter"),
        "{text}"
    );
    assert!(
        text.contains("# TYPE llamacpp:predicted_tokens_seconds gauge"),
        "{text}"
    );

    // LoRA adapters.
    let (status, body) = call_json(&f.app, "GET", "/lora-adapters", Some(API_KEY), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!([]));
    let (status, _) = call_json(
        &f.app,
        "POST",
        "/lora-adapters",
        Some(API_KEY),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = call_json(
        &f.app,
        "POST",
        "/lora-adapters",
        Some(API_KEY),
        Some(json!([])),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);

    // Control endpoint.
    let (status, body) = call_json(
        &f.app,
        "POST",
        "/v1/chat/completions/control",
        Some(API_KEY),
        Some(json!({"id": "chatcmpl-1", "action": "reasoning_end"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], json!(false));

    // Unload + not running errors.
    let (status, body) = call_json(
        &f.app,
        "POST",
        "/models/unload",
        Some(API_KEY),
        Some(json!({"model": MODEL})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], json!(true));

    let (status, body) = call_json(
        &f.app,
        "POST",
        "/models/unload",
        Some(API_KEY),
        Some(json!({"model": MODEL})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["message"], json!("model is not running"));

    // GET /models/status model-router view.
    let (status, body) = call_json(&f.app, "GET", "/models/status", Some(API_KEY), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["object"], json!("list"));
    assert!(body["data"].as_array().unwrap().len() >= 2);
}

#[tokio::test]
async fn models_sse_emits_model_status_snapshot_frames() {
    let f = fixture_with_upstreams("sse", vec![]).await;
    let response = f
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/models/sse")
                .header(header::AUTHORIZATION, format!("Bearer {API_KEY}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let mut stream = response.into_body().into_data_stream();
    let mut collected = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while collected.matches("\"event\":\"model_status\"").count() < 2 {
        let next = tokio::time::timeout_at(deadline, stream.next())
            .await
            .expect("SSE initial snapshot arrives before deadline")
            .expect("stream not closed")
            .expect("chunk ok");
        collected.push_str(&String::from_utf8_lossy(&next));
    }
    assert!(
        collected.starts_with("data: ") || collected.contains("\ndata: "),
        "{collected}"
    );
    let events = sse_data_events(collected.as_bytes());
    assert!(events.iter().any(|e| e["model"] == json!(MODEL)));
}

#[tokio::test]
async fn native_embeddings_rerank_and_token_endpoints() {
    let f = fixture_with_upstreams("vectors", vec![]).await;
    // Ensure the embedding model is loaded before calling embed endpoints.
    let _ = call_json(
        &f.app,
        "POST",
        "/models/load",
        Some(API_KEY),
        Some(json!({"model": MODEL})),
    )
    .await;

    let (status, body) = call_json(
        &f.app,
        "POST",
        "/embedding",
        Some(API_KEY),
        Some(json!({"content": ["alpha", "beta"], "model": MODEL})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let items = body.as_array().expect("native embeddings array");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["index"], json!(0));
    let outer = items[0]["embedding"].as_array().unwrap();
    assert_eq!(outer.len(), 1, "pooled embedding is nested per sequence");
    assert!(!outer[0].as_array().unwrap().is_empty());

    // /rerank Jina format (documents key).
    let (status, body) = call_json(
        &f.app,
        "POST",
        "/rerank",
        Some(API_KEY),
        Some(json!({
            "model": MODEL,
            "query": "apple fruit",
            "documents": ["apple pie recipe", "quantum physics", "green apple"],
            "top_n": 2,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["object"], json!("list"));
    assert_eq!(body["model"], json!(MODEL));
    let results = body["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert!(
        results[0]["relevance_score"].as_f64().unwrap()
            >= results[1]["relevance_score"].as_f64().unwrap()
    );

    // TEI format (texts key) returns bare array with score + optional text.
    let (status, body) = call_json(
        &f.app,
        "POST",
        "/v1/rerank",
        Some(API_KEY),
        Some(json!({
            "model": MODEL,
            "query": "apple fruit",
            "texts": ["apple pie recipe", "quantum physics", "green apple"],
            "top_n": 3,
            "return_text": true,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let arr = body.as_array().expect("TEI bare array");
    assert_eq!(arr.len(), 3);
    assert!(arr[0].get("score").is_some());
    assert!(arr[0]["text"].is_string());

    // Bad rerank requests use native error envelope.
    let (status, body) = call_json(
        &f.app,
        "POST",
        "/reranking",
        Some(API_KEY),
        Some(json!({"documents": []})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["error"]["message"],
        json!("\"query\" must be provided")
    );

    // apply-template from inline body and from manifest on ALT.
    let (status, body) = call_json(
        &f.app,
        "POST",
        "/apply-template",
        Some(API_KEY),
        Some(json!({
            "model": ALT,
            "messages": [{"role": "user", "content": "Hello"}],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["prompt"], json!("user:Hello\n"));

    let (status, body) = call_json(
        &f.app,
        "POST",
        "/apply-template",
        Some(API_KEY),
        Some(json!({
            "model": MODEL,
            "messages": [{"role": "system", "content": "sys"}, {"role": "user", "content": "hi"}],
            "chat_template": "{% for m in messages %}[{{ m.role }}]{{ m.content }}{% endfor %}",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["prompt"], json!("[system]sys[user]hi"));

    // tokenize / detokenize honest responses.
    let (status, body) =
        call_json(&f.app, "POST", "/tokenize", Some(API_KEY), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"tokens": []}));
    let (status, body) = call_json(
        &f.app,
        "POST",
        "/tokenize",
        Some(API_KEY),
        Some(json!({"content": "hello"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(body["error"]["type"], json!("not_supported_error"));
    let (status, _) = call_json(
        &f.app,
        "POST",
        "/detokenize",
        Some(API_KEY),
        Some(json!({"tokens": [1, 2]})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);

    // input_tokens endpoints for chat and responses, plus non-/v1 aliases.
    for uri in [
        "/chat/completions/input_tokens",
        "/v1/chat/completions/input_tokens",
    ] {
        let (status, body) = call_json(
            &f.app,
            "POST",
            uri,
            Some(API_KEY),
            Some(json!({"model": MODEL, "messages": [{"role": "user", "content": "hello world"}]})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["object"], json!("response.input_tokens"));
        assert!(body["input_tokens"].as_u64().unwrap() > 0);
    }
    for uri in ["/responses/input_tokens", "/v1/responses/input_tokens"] {
        let (status, body) = call_json(
            &f.app,
            "POST",
            uri,
            Some(API_KEY),
            Some(json!({"model": MODEL, "input": "hello world"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["object"], json!("response.input_tokens"));
        assert!(body["input_tokens"].as_u64().unwrap() > 0);
    }

    // Non-/v1 OpenAI aliases `/chat/completions` and `/responses` work.
    let (status, body) = call_json(
        &f.app,
        "POST",
        "/chat/completions",
        Some(API_KEY),
        Some(json!({"model": MODEL, "messages": [{"role": "user", "content": "say hello"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["object"], json!("chat.completion"));
}

#[tokio::test]
async fn native_completion_relays_to_openai_upstream_and_maps_model() {
    let captured: Arc<StdMutex<Vec<(String, Value)>>> = Arc::new(StdMutex::new(Vec::new()));
    let sink = captured.clone();
    let upstream_app = Router::new().route(
        "/completion",
        axum::routing::post(move |body: axum::Json<Value>| {
            let sink = sink.clone();
            async move {
                sink.lock()
                    .unwrap()
                    .push(("upstream".to_owned(), body.0.clone()));
                axum::Json(json!({
                    "content": "native upstream answer",
                    "stop": true,
                    "stop_type": "eos",
                    "index": 0,
                    "tokens_predicted": 3,
                    "tokens_evaluated": 2,
                }))
                .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, upstream_app).await.unwrap();
    });

    let mut provider = UpstreamProvider {
        name: "native-up".to_owned(),
        kind: UpstreamKind::OpenAi,
        base_url: format!("http://{addr}/v1"),
        api_key: Some("up-key".to_owned()),
        models: vec!["public-up".to_owned()],
        prefer: true,
        ..UpstreamProvider::default()
    };
    provider
        .model_map
        .insert("public-up".to_owned(), "actual-up".to_owned());

    let f = fixture_with_upstreams("native-upstream", vec![provider]).await;
    let (status, body) = call_json(
        &f.app,
        "POST",
        "/completion",
        Some(API_KEY),
        Some(json!({"model": "public-up", "prompt": "hello from client", "n_predict": 12})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["content"], json!("native upstream answer"));
    assert_eq!(body["stop"], json!(true));

    let captured = captured.lock().unwrap();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].1["model"], json!("actual-up"));
    assert_eq!(captured[0].1["prompt"], json!("hello from client"));
    assert_eq!(captured[0].1["n_predict"], json!(12));
}

#[tokio::test]
async fn batch_completion_indices_and_nested_response_fields() {
    let f = fixture_with_upstreams("batch-fields", vec![]).await;

    let (status, body) = call_json(
        &f.app,
        "POST",
        "/completion",
        Some(API_KEY),
        Some(json!({
            "model": MODEL,
            "prompt": ["first prompt", "second prompt"],
            "n_predict": 7,
            "response_fields": ["content", "index", "generation_settings/n_predict"],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let arr = body.as_array().expect("batch returns JSON array");
    assert_eq!(arr.len(), 2, "{body}");
    assert_eq!(arr[0]["index"], json!(0), "batch index 0: {body}");
    assert_eq!(arr[1]["index"], json!(1), "batch index 1: {body}");
    assert_eq!(arr[0]["generation_settings/n_predict"], json!(7));
    assert_eq!(
        arr[0].as_object().unwrap().len(),
        3,
        "only requested fields present"
    );

    // `response_fields: []` disables filtering (llama-server semantics).
    let (status, body) = call_json(
        &f.app,
        "POST",
        "/completion",
        Some(API_KEY),
        Some(json!({"model": MODEL, "prompt": "single", "response_fields": []})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.get("generation_settings").is_some(), "{body}");
    assert!(body.get("timings").is_some(), "{body}");
}

#[tokio::test]
async fn native_auto_model_routes_and_metrics_cover_openai_chat() {
    // Disabled routing rejects `"model": "auto"` with native 400.
    let f = fixture_with_upstreams("auto-disabled", vec![]).await;
    let (status, body) = call_json(
        &f.app,
        "POST",
        "/completion",
        Some(API_KEY),
        Some(json!({"model": "auto", "prompt": "hi"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["type"], json!("invalid_request_error"));

    // Enabled routing resolves `"auto"` to default_model.
    let routing = bicycle_router::config::RoutingConfig {
        enabled: true,
        default_model: ALT.to_owned(),
        ..bicycle_router::config::RoutingConfig::default()
    };
    let f = fixture_full("auto-enabled", vec![], routing).await;
    let (status, body) = call_json(
        &f.app,
        "POST",
        "/completion",
        Some(API_KEY),
        Some(json!({"model": "auto", "prompt": "route me"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["model"], json!(ALT), "{body}");

    // Metrics predicted tokens increase from OpenAI chat too, not only /completion.
    let before = metrics_value(&f.app, "tokens_predicted_total").await;
    let (status, body) = call_json(
        &f.app,
        "POST",
        "/v1/chat/completions",
        Some(API_KEY),
        Some(json!({
            "model": MODEL,
            "messages": [{"role": "user", "content": "say something"}],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let after = metrics_value(&f.app, "tokens_predicted_total").await;
    assert!(
        after > before,
        "tokens_predicted_total must advance on /v1/chat/completions ({before} -> {after})"
    );
}

async fn metrics_value(app: &Router, name: &str) -> f64 {
    let (status, _, bytes) = call(app, "GET", "/metrics", Some(API_KEY), None).await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8_lossy(&bytes);
    let prefix = format!("llamacpp:{name} ");
    text.lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .and_then(|v| v.trim().parse::<f64>().ok())
        .unwrap_or(0.0)
}
