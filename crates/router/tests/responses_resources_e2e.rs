//! End-to-end `/v1/responses` stored-resource lifecycle, `previous_response_id`
//! context chaining and native upstream proxying driven by the official
//! `async-openai` HTTP client (plus `/v1/models` checked by both official
//! `async-openai` and `anthropic` clients), over loopback TCP.

mod common;

use std::{
    path::PathBuf,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use anthropic::types::models::ModelListParams;
use async_openai::{
    Client,
    config::OpenAIConfig,
    error::OpenAIError,
    types::responses::{
        CreateResponse, CreateResponseArgs, InputParam, ResponseStreamEvent, TokenCountsBody,
    },
};
use bicycle_router::{
    api::build_router,
    config::{RepoConfig, RouterConfig, UpstreamKind, UpstreamProvider},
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
    engine::{Engine, MockEngine},
    session::{Session, SessionConfig},
};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tokio_stream::{StreamExt as _, wrappers::TcpListenerStream};

const MODEL: &str = "mock-model";
const API_KEY: &str = "sk-resp-resources";

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-resp-res-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

struct Fixture {
    openai: Client<OpenAIConfig>,
    anthropic: anthropic::Client,
    worker: tokio::task::JoinHandle<Result<(), bicycle_worker_core::session::SessionError>>,
    server: tokio::task::JoinHandle<()>,
    dir: PathBuf,
}

impl Fixture {
    async fn shutdown(self) {
        self.worker.abort();
        self.server.abort();
        let _ = tokio::join!(self.worker, self.server);
        std::fs::remove_dir_all(self.dir).expect("remove temp dir");
    }
}

async fn fixture_with(
    name: &str,
    engine: impl Engine + 'static,
    upstreams: Vec<UpstreamProvider>,
) -> Fixture {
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

    let grpc_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind grpc");
    let grpc_addr = grpc_listener.local_addr().expect("grpc addr");
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(link.into_server())
            .serve_with_incoming(TcpListenerStream::new(grpc_listener))
            .await
            .expect("grpc server");
    });

    let mut session_config =
        SessionConfig::new(format!("http://{grpc_addr}"), "phone-1", "", "Pixel");
    session_config.pairing_secret = pairing_secret;
    session_config.installed_models = vec![MODEL.into()];
    let session = Session::new(session_config, Box::new(engine));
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
        upstreams,
        api: bicycle_router::config::ApiConfig {
            key: Some(API_KEY.into()),
            ..Default::default()
        },
        ..RouterConfig::default()
    };
    let repo = Arc::new(ModelRepository::open(dir.join("repo")).expect("model repo"));
    let downloads = DownloadManager::new(repo.clone(), 1).expect("downloads");
    let app = build_router(AppState {
        config: Arc::new(config),
        repo,
        registry,
        workers: connections,
        scheduler,
        pairing,
        api_keys: Arc::new(bicycle_router::control::access::api_keys::ApiKeyStore::in_memory()),
        sessions: Arc::new(SessionStore::open_in_memory().await.expect("session store")),
        kb: Arc::new(
            bicycle_kb::KbStore::open_in_memory()
                .await
                .expect("kb store"),
        ),
        runtimes: Default::default(),
        downloads,
    });

    let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind http");
    let http_addr = http_listener.local_addr().expect("http addr");
    let base_url = format!("http://{http_addr}");
    let server = tokio::spawn(async move {
        axum::serve(http_listener, app).await.expect("http server");
    });

    let openai = Client::with_config(
        OpenAIConfig::new()
            .with_api_base(format!("{base_url}/v1"))
            .with_api_key(API_KEY),
    );
    let anthropic = anthropic::Client::builder()
        .api_key(API_KEY)
        .base_url(base_url.clone())
        .max_retries(0)
        .build()
        .expect("anthropic client");
    Fixture {
        openai,
        anthropic,
        worker,
        server,
        dir,
    }
}

fn status_of(err: &OpenAIError) -> u16 {
    match err {
        OpenAIError::ApiError(resp) => resp.status_code.as_u16(),
        other => panic!("expected OpenAI ApiError, got {other:?}"),
    }
}

fn text_request(input: &str) -> CreateResponse {
    CreateResponseArgs::default()
        .model(MODEL)
        .input(InputParam::Text(input.to_owned()))
        .build()
        .expect("create response request")
}

#[tokio::test]
async fn local_responses_store_chain_stream_and_official_sdk_resources() {
    let engine = common::ScriptedEngine::new(&["first answer", "second answer", "streamed answer"]);
    let prompts = engine.prompts();
    let fixture = fixture_with("local-store", engine, Vec::new()).await;
    let responses = fixture.openai.responses();

    // Turn 1: `store` defaults to true, so retrieve and input_items work right away.
    let turn1 = responses
        .create(text_request("alpha-question-marker"))
        .await
        .expect("turn 1 create");
    let retrieved = responses
        .retrieve(&turn1.id)
        .await
        .expect("retrieve turn 1");
    assert_eq!(retrieved.id, turn1.id);
    assert_eq!(retrieved.status, turn1.status);

    let items = responses
        .list_input_items(&turn1.id)
        .await
        .expect("input items turn 1");
    assert_eq!(items.object, "list");
    assert!(!items.has_more);
    assert!(!items.data.is_empty());

    // Turn 2 chains context from stored response #1 via `previous_response_id`
    // (prompt_cache_key/session_id are not set).
    let turn2_req = CreateResponseArgs::default()
        .model(MODEL)
        .input(InputParam::Text("beta-followup-marker".to_owned()))
        .previous_response_id(turn1.id.clone())
        .build()
        .expect("turn 2 request");
    let turn2 = responses.create(turn2_req).await.expect("turn 2 create");
    assert_ne!(turn2.id, turn1.id);
    {
        let recorded = prompts.lock().unwrap();
        assert!(recorded.len() >= 2, "{recorded:#?}");
        let second = &recorded[1];
        let pos_q = second
            .find("alpha-question-marker")
            .expect("prior user prompt");
        let pos_a = second.find("first answer").expect("prior assistant reply");
        let pos_new = second.find("beta-followup-marker").expect("new user input");
        assert!(pos_q < pos_a && pos_a < pos_new, "{second}");
    }

    // Streaming turn is persisted once `response.completed` flushes and EOF is read.
    let mut stream = responses
        .create_stream(text_request("stream-turn-marker"))
        .await
        .expect("create stream");
    let mut stream_id = None;
    let mut completed_text = String::new();
    while let Some(event) = stream.next().await {
        match event.expect("stream event") {
            ResponseStreamEvent::ResponseOutputTextDelta(delta) => {
                completed_text.push_str(&delta.delta);
            }
            ResponseStreamEvent::ResponseCompleted(done) => {
                stream_id = Some(done.response.id);
            }
            _ => {}
        }
    }
    let stream_id = stream_id.expect("response.completed id");
    assert_eq!(completed_text, "streamed answer");
    let retrieved_stream = responses
        .retrieve(&stream_id)
        .await
        .expect("retrieve streamed response");
    assert_eq!(retrieved_stream.id, stream_id);

    // Local input_tokens estimate works via the official SDK type.
    let counts = responses
        .get_input_token_counts(TokenCountsBody {
            model: Some(MODEL.into()),
            input: Some(InputParam::Text("count this text".to_owned())),
            ..Default::default()
        })
        .await
        .expect("input token counts");
    assert!(counts.input_tokens > 0);

    // Cancel on a non-background local response returns 400.
    let cancel_err = responses
        .cancel(&turn1.id)
        .await
        .expect_err("local cancel should fail");
    assert_eq!(status_of(&cancel_err), 400);

    // `store: false` responses are not retrievable.
    let mut nostore = text_request("do not store me");
    nostore.store = Some(false);
    let nostore = responses.create(nostore).await.expect("store false create");
    let missing = responses
        .retrieve(&nostore.id)
        .await
        .expect_err("store:false must not be stored");
    assert_eq!(status_of(&missing), 404);

    // Delete removes the stored response; second delete and retrieve are 404.
    let deleted = responses.delete(&turn1.id).await.expect("delete turn 1");
    assert!(deleted.deleted);
    assert_eq!(deleted.id, turn1.id);
    assert_eq!(deleted.object, "response.deleted");
    assert_eq!(
        status_of(&responses.retrieve(&turn1.id).await.expect_err("deleted")),
        404
    );
    assert_eq!(
        status_of(
            &responses
                .delete(&turn1.id)
                .await
                .expect_err("double delete")
        ),
        404
    );

    fixture.shutdown().await;
}

async fn spawn_openai_responses_upstream() -> (String, tokio::task::JoinHandle<()>) {
    use axum::{Json, Router, extract::Path, response::IntoResponse, routing::post};

    fn native_resp(id: &str, status: &str) -> Value {
        json!({
            "id": id,
            "object": "response",
            "created_at": 1700000000u64,
            "status": status,
            "model": "up-a",
            "output": [],
            "parallel_tool_calls": false,
            "tool_choice": "auto",
            "tools": []
        })
    }

    let app = Router::new()
        .route(
            "/v1/responses",
            post(|Json(body): Json<Value>| async move {
                let id = body["previous_response_id"]
                    .as_str()
                    .map(|prev| format!("resp_after_{prev}"))
                    .unwrap_or_else(|| "resp_bg_up_1".to_owned());
                Json(native_resp(&id, "in_progress"))
            }),
        )
        .route(
            "/v1/responses/{id}",
            axum::routing::get(|Path(id): Path<String>| async move {
                if id == "resp_definitely_missing" {
                    return (
                        axum::http::StatusCode::NOT_FOUND,
                        Json(json!({"error": {"message": "no such response", "type": "invalid_request_error"}})),
                    )
                        .into_response();
                }
                Json(native_resp(&id, "in_progress")).into_response()
            })
            .delete(|Path(id): Path<String>| async move {
                Json(json!({"id": id, "object": "response.deleted", "deleted": true}))
            }),
        )
        .route(
            "/v1/responses/{id}/cancel",
            post(|Path(id): Path<String>| async move { Json(native_resp(&id, "cancelled")) }),
        )
        .route(
            "/v1/responses/{id}/input_items",
            axum::routing::get(|Path(_id): Path<String>| async move {
                Json(json!({
                    "object": "list",
                    "first_id": "item-up-1",
                    "last_id": "item-up-1",
                    "has_more": false,
                    "data": [{"id": "item-up-1", "type": "message"}]
                }))
            }),
        )
        .route(
            "/v1/responses/input_tokens",
            post(|Json(_body): Json<Value>| async move {
                Json(json!({"object": "response.input_tokens", "input_tokens": 91}))
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock upstream");
    let addr = listener.local_addr().expect("upstream addr");
    let handle = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve mock upstream");
    });
    (format!("http://{addr}"), handle)
}

#[tokio::test]
async fn upstream_responses_proxy_and_dual_model_sdk_pagination() {
    let (upstream_base, upstream_server) = spawn_openai_responses_upstream().await;
    let upstream = UpstreamProvider {
        name: "oai-up".into(),
        kind: UpstreamKind::OpenAi,
        base_url: format!("{upstream_base}/v1"),
        api_key: Some("up-key".into()),
        models: vec!["up-a".into(), "up-b".into()],
        ..UpstreamProvider::default()
    };
    let fixture = fixture_with("up-proxy", MockEngine::default(), vec![upstream]).await;

    // Background Responses go straight to native upstream `/v1/responses` and
    // are cached by id so retrieve/delete/cancel know which provider to call.
    let mut bg_req = text_request("run in background");
    bg_req.model = Some("up-a".into());
    bg_req.background = Some(true);
    let bg = fixture
        .openai
        .responses()
        .create(bg_req)
        .await
        .expect("upstream background create");
    assert_eq!(bg.id, "resp_bg_up_1");
    assert_eq!(
        bg.status,
        bicycle_protocol::responses::ResponseStatus::InProgress
    );

    let got = fixture
        .openai
        .responses()
        .retrieve(&bg.id)
        .await
        .expect("proxy retrieve");
    assert_eq!(got.id, bg.id);

    let cancelled = fixture
        .openai
        .responses()
        .cancel(&bg.id)
        .await
        .expect("proxy cancel");
    assert_eq!(
        cancelled.status,
        bicycle_protocol::responses::ResponseStatus::Cancelled
    );

    // `previous_response_id` is forwarded verbatim to the OpenAI upstream.
    let mut chained_req = text_request("continue upstream");
    chained_req.model = Some("up-a".into());
    chained_req.previous_response_id = Some("resp_prior_up".into());
    let chained = fixture
        .openai
        .responses()
        .create(chained_req)
        .await
        .expect("upstream chained create");
    assert_eq!(chained.id, "resp_after_resp_prior_up");

    let items = fixture
        .openai
        .responses()
        .list_input_items(&bg.id)
        .await
        .expect("proxy input items");
    assert_eq!(items.data.len(), 1);

    let counts = fixture
        .openai
        .responses()
        .get_input_token_counts(TokenCountsBody {
            model: Some("up-a".into()),
            input: Some(InputParam::Text("tokens".to_owned())),
            ..Default::default()
        })
        .await
        .expect("proxy input tokens");
    assert_eq!(counts.input_tokens, 91);

    let deleted = fixture
        .openai
        .responses()
        .delete(&bg.id)
        .await
        .expect("proxy delete");
    assert!(deleted.deleted);

    // Unknown id on upstream returns 404 through the proxy.
    assert_eq!(
        status_of(
            &fixture
                .openai
                .responses()
                .retrieve("resp_definitely_missing")
                .await
                .expect_err("missing upstream response")
        ),
        404
    );

    // `/v1/models` dual shape: both official SDKs list/retrieve and Anthropic
    // SDK paginates with limit=1 via `next_page()` (`after_id` cursor).
    let oai_list = fixture
        .openai
        .models()
        .list()
        .await
        .expect("oai list models");
    assert!(oai_list.data.iter().any(|m| m.id == "up-a"));
    let oai_one = fixture
        .openai
        .models()
        .retrieve("up-b")
        .await
        .expect("oai get");
    assert_eq!(oai_one.id, "up-b");

    let mut seen = Vec::new();
    let mut page = fixture
        .anthropic
        .models()
        .list(ModelListParams::new().limit(1))
        .await
        .expect("anthropic page 1");
    loop {
        assert_eq!(page.len(), 1);
        seen.extend(page.data.iter().map(|m| m.id.clone()));
        match page.next_page() {
            Some(next) => page = next.await.expect("next anthropic page"),
            None => break,
        }
    }
    assert!(seen.contains(&"up-a".to_owned()), "{seen:?}");
    assert!(seen.contains(&"up-b".to_owned()), "{seen:?}");
    let mut dedup = seen.clone();
    dedup.sort();
    dedup.dedup();
    assert_eq!(
        dedup.len(),
        seen.len(),
        "pages must not repeat ids: {seen:?}"
    );

    fixture.shutdown().await;
    upstream_server.abort();
    let _ = upstream_server.await;
}

#[tokio::test]
async fn local_background_create_cancel_and_stream_retrieve() {
    use bicycle_protocol::responses::ResponseStatus;

    // Slow engine: 40 pieces * 25ms = ~1s per generation, cancellable via abort flag.
    let text_pieces: Vec<String> = (0..40)
        .map(|i| {
            if i == 0 {
                "{\"action\":\"final\",\"content\":\"".to_owned()
            } else if i == 39 {
                "end\"}".to_owned()
            } else {
                format!("p{i}")
            }
        })
        .collect();
    let engine = MockEngine::new(text_pieces).slow(std::time::Duration::from_millis(25));
    let fixture = fixture_with("local-bg", engine, Vec::new()).await;
    let responses = fixture.openai.responses();

    // 1) Create background response -> immediate in_progress + background flag.
    let mut req = text_request("background job");
    req.background = Some(true);
    let bg = responses.create(req).await.expect("bg create");
    assert_eq!(bg.status, ResponseStatus::InProgress, "{bg:?}");
    assert_eq!(bg.background, Some(true));

    // 2) Retrieve while running (non-stream): status is queued/in_progress.
    let running = responses
        .retrieve(&bg.id)
        .await
        .expect("bg retrieve while running");
    assert_eq!(running.id, bg.id);

    // 3) Cancel while running -> cancelled, persisted.
    let cancelled = responses.cancel(&bg.id).await.expect("bg cancel");
    assert_eq!(cancelled.status, ResponseStatus::Cancelled, "{cancelled:?}");
    let after_cancel = responses
        .retrieve(&bg.id)
        .await
        .expect("bg retrieve after cancel");
    assert_eq!(after_cancel.status, ResponseStatus::Cancelled);

    // 4) Second background response runs to completion via `retrieve_stream`
    //    (`GET /v1/responses/{id}?stream=true`).
    let mut req2 = text_request("background job 2");
    req2.background = Some(true);
    let bg2 = responses.create(req2).await.expect("bg2 create");
    let mut stream = responses
        .retrieve_stream(&bg2.id)
        .await
        .expect("retrieve_stream on local background");
    let mut saw_created = false;
    let mut completed = None;
    let mut text = String::new();
    while let Some(ev) = stream.next().await {
        match ev.expect("retrieve_stream event") {
            ResponseStreamEvent::ResponseCreated(_) => saw_created = true,
            ResponseStreamEvent::ResponseOutputTextDelta(d) => text.push_str(&d.delta),
            ResponseStreamEvent::ResponseCompleted(done) => completed = Some(done.response),
            _ => {}
        }
    }
    assert!(saw_created, "retrieve_stream must include response.created");
    let completed = completed.expect("retrieve_stream response.completed");
    assert_eq!(completed.id, bg2.id);
    assert_eq!(completed.status, ResponseStatus::Completed);
    assert!(
        text.contains('p') && text.contains("end"),
        "streamed text: {text}"
    );

    // Once completed, retrieve_stream is also a valid event replay (SDK parses it).
    let mut replay = responses
        .retrieve_stream(&bg2.id)
        .await
        .expect("retrieve_stream after completion");
    let mut replay_completed = false;
    while let Some(ev) = replay.next().await {
        if let ResponseStreamEvent::ResponseCompleted(done) = ev.expect("replay event") {
            assert_eq!(done.response.status, ResponseStatus::Completed);
            replay_completed = true;
        }
    }
    assert!(replay_completed);
    let retrieved2 = responses
        .retrieve(&bg2.id)
        .await
        .expect("retrieve completed bg");
    assert_eq!(retrieved2.status, ResponseStatus::Completed);
    let items2 = responses
        .list_input_items(&bg2.id)
        .await
        .expect("bg input items");
    assert!(!items2.data.is_empty());

    // Cancel on completed non-background response is still 400.
    assert_eq!(
        status_of(
            &responses
                .cancel(&bg2.id)
                .await
                .expect_err("cancel completed bg")
        ),
        400
    );

    fixture.shutdown().await;
}

#[tokio::test]
async fn responses_parallel_tool_calls_stream_and_nonstream() {
    use async_openai::types::responses::Tool;
    use bicycle_protocol::responses::{OutputItem, ResponseStatus};

    const CALLS_ENV: &str = r#"{"action":"tool","calls":[{"name":"search","arguments":{"q":"rust"}},{"name":"weather","arguments":{"city":"SH"}}]}"#;
    let pieces: Vec<String> = CALLS_ENV.chars().map(|c| c.to_string()).collect();
    let engine = MockEngine::new(pieces).slow(std::time::Duration::from_millis(1));
    let fixture = fixture_with("resp-multi-tools", engine, Vec::new()).await;

    let tools: Vec<Tool> = vec![
        serde_json::from_value(json!({"type":"function","name":"search","description":"web search","parameters":{"type":"object"}})).unwrap(),
        serde_json::from_value(json!({"type":"function","name":"weather","description":"weather","parameters":{"type":"object"}})).unwrap(),
    ];

    // Non-stream with a second fixture (engine repeats same scripted envelope).
    let nonstream_fixture = fixture_with(
        "resp-multi-nonstream",
        MockEngine::new([CALLS_ENV]),
        Vec::new(),
    )
    .await;
    let mut nreq = text_request("call tools");
    nreq.tools = Some(tools.clone());
    let nresp = nonstream_fixture
        .openai
        .responses()
        .create(nreq)
        .await
        .expect("non-stream multi tool create");
    assert_eq!(nresp.output.len(), 2, "{nresp:?}");
    for item in &nresp.output {
        match item {
            OutputItem::FunctionCall(fc) => {
                assert!(matches!(fc.name.as_str(), "search" | "weather"));
                let parsed: Value = serde_json::from_str(&fc.arguments).unwrap();
                if fc.name == "search" {
                    assert_eq!(parsed, json!({"q": "rust"}));
                } else {
                    assert_eq!(parsed, json!({"city": "SH"}));
                }
            }
            other => panic!("expected FunctionCall, got {other:?}"),
        }
    }
    nonstream_fixture.shutdown().await;

    let mut sreq = text_request("call tools stream");
    sreq.tools = Some(tools);
    let mut stream = fixture
        .openai
        .responses()
        .create_stream(sreq)
        .await
        .expect("create tool stream");
    let mut arg_deltas = 0usize;
    let mut added_calls = 0usize;
    let mut completed = None;
    while let Some(ev) = stream.next().await {
        match ev.expect("tool stream event") {
            ResponseStreamEvent::ResponseFunctionCallArgumentsDelta(d) => {
                arg_deltas += 1;
                assert!(d.output_index == 0 || d.output_index == 1);
            }
            ResponseStreamEvent::ResponseOutputItemAdded(a) => {
                if matches!(a.item, OutputItem::FunctionCall(_)) {
                    added_calls += 1;
                }
            }
            ResponseStreamEvent::ResponseCompleted(done) => completed = Some(done.response),
            _ => {}
        }
    }
    assert_eq!(added_calls, 2, "two function_call items added");
    assert!(arg_deltas > 10, "incremental args deltas: {arg_deltas}");
    let completed = completed.expect("response.completed");
    assert_eq!(completed.status, ResponseStatus::Completed);
    assert_eq!(completed.output.len(), 2, "{completed:?}");

    // Persisted snapshot is retrievable with the two function calls.
    let got = fixture
        .openai
        .responses()
        .retrieve(&completed.id)
        .await
        .expect("retrieve tool response");
    assert_eq!(got.output.len(), 2);

    fixture.shutdown().await;
}
