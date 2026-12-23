//! End-to-end compatibility against the official `anthropic` Rust SDK HTTP
//! client over loopback TCP (non-streaming, SSE-to-EOF, tools, count_tokens and
//! structured API errors).

mod common;

use anthropic::{
    Client,
    error::CallError,
    types::{
        messages::{
            ContentBlock, ContentBlockDelta, ContentBlockParam, MessageContentParam,
            MessageCountTokensParams, MessageCreateParams, MessageCreateSystem, MessageParam,
            MessageStreamEvent, StopReason, Tool, ToolChoice, ToolUnion,
        },
        models::{ModelListParams, ModelRetrieveParams},
    },
};
use common::{install_repo_model, wait_for};
use serde_json::json;
use std::{
    path::PathBuf,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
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
    engine::{Engine, MockEngine},
    session::{Session, SessionConfig},
};
use tokio::sync::Mutex as AsyncMutex;
use tokio_stream::wrappers::TcpListenerStream;

const MODEL: &str = "mock-model";
const API_KEY: &str = "sk-anthropic-sdk-test";

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-anthropic-sdk-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

struct Fixture {
    client: Client,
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

async fn fixture_with_engine(name: &str, engine: impl Engine + 'static) -> Fixture {
    let dir = temp_dir(name);
    let repo_root = dir.join("repo");
    install_repo_model(&repo_root, MODEL);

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
    let session = Session::new(session_config, Box::new(engine));
    let worker = tokio::spawn(session.run());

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
    let server = tokio::spawn(async move {
        axum::serve(http_listener, app).await.expect("http server");
    });

    let client = Client::builder()
        .api_key(API_KEY)
        .base_url(format!("http://{http_addr}"))
        .max_retries(0)
        .build()
        .expect("anthropic client");
    Fixture {
        client,
        worker,
        server,
        dir,
    }
}

fn user_params(content: impl Into<MessageContentParam>, max_tokens: i64) -> MessageCreateParams {
    MessageCreateParams::new(MODEL, [MessageParam::user(content)], max_tokens)
}

fn text_of(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

#[tokio::test]
async fn anthropic_official_sdk_local_end_to_end() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = fixture_with_engine("messages", MockEngine::default()).await;
    let client = &fixture.client;

    // Non-streaming message via `client.messages().create`.
    let params = user_params("hi", 64)
        .system(MessageCreateSystem::Text("You are helpful.".into()))
        .stop_sequences(vec!["never-match".to_owned()])
        .extra_field("temperature", 0.4)
        .extra_field("top_k", 20);
    let message = client.messages().create(params).await?;
    assert!(message.id.starts_with("msg_"), "id: {}", message.id);
    assert_eq!(message.model.as_str(), MODEL);
    assert_eq!(text_of(&message.content), "Hello from mock!");
    assert_eq!(message.stop_reason, Some(StopReason::EndTurn));
    assert_eq!(message.usage.output_tokens, 4);

    // Stop sequences via SDK typed parameter.
    let stopped = client
        .messages()
        .create(user_params("hi", 64).stop_sequences(vec!["mock".to_owned()]))
        .await?;
    assert_eq!(text_of(&stopped.content), "Hello from ");
    assert_eq!(stopped.stop_reason, Some(StopReason::StopSequence));

    // Streaming message via `create_stream`: decode every event until clean EOF
    // after `message_stop` (no trailing `[DONE]`, no stream decode errors).
    let mut stream = client
        .messages()
        .create_stream(user_params("hi", 64))
        .await?;
    let mut saw_start = false;
    let mut saw_stop = false;
    let mut last_was_stop = false;
    let mut streamed = String::new();
    while let Some(event) = stream.try_next().await? {
        if saw_stop {
            panic!("received event after message_stop: {event:?}");
        }
        last_was_stop = matches!(event, MessageStreamEvent::MessageStop(_));
        match event {
            MessageStreamEvent::MessageStart(_) => saw_start = true,
            MessageStreamEvent::ContentBlockDelta(delta) => {
                if let ContentBlockDelta::Text(text) = delta.delta {
                    streamed.push_str(&text.text);
                }
            }
            MessageStreamEvent::MessageStop(_) => saw_stop = true,
            _ => {}
        }
    }
    assert!(saw_start, "stream must emit message_start");
    assert!(
        saw_stop && last_was_stop,
        "stream must end on message_stop then EOF"
    );
    assert_eq!(streamed, "Hello from mock!");

    // `count_tokens` decodes into the SDK's `MessageTokensCount`.
    let count = client
        .messages()
        .count_tokens(
            MessageCountTokensParams::builder()
                .messages([MessageParam::user("hello world")])
                .model(MODEL)
                .build(),
        )
        .await?;
    assert!(
        count.input_tokens > 0,
        "input_tokens: {}",
        count.input_tokens
    );

    // Structured API error decoding: unknown model is a typed 404.
    let err = client
        .messages()
        .create(MessageCreateParams::new(
            "missing-model",
            [MessageParam::user("hi")],
            32,
        ))
        .await
        .expect_err("unknown model must fail");
    match err {
        CallError::Api(api) => {
            assert_eq!(api.status().as_u16(), 404, "{api}");
            assert!(
                api.message().unwrap_or("").contains("missing-model"),
                "{api}"
            );
        }
        other => panic!("expected CallError::Api, got {other:?}"),
    }

    fixture.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn anthropic_official_sdk_tools_and_local_validation()
-> Result<(), Box<dyn std::error::Error>> {
    let tool_reply = r#"{"action":"tool","name":"get_weather","arguments":{"city":"Paris"}}"#;
    let fixture = fixture_with_engine(
        "tools",
        MockEngine::new([tool_reply, "Here is the weather in Paris."]),
    )
    .await;
    let client = &fixture.client;

    let tool: Tool = serde_json::from_value(json!({
        "name": "get_weather",
        "description": "Look up weather for a city",
        "input_schema": {
            "type": "object",
            "properties": { "city": { "type": "string" } },
            "required": ["city"]
        }
    }))
    .expect("valid tool schema");
    let message = client
        .messages()
        .create(
            user_params("weather in Paris?", 128)
                .tools(vec![ToolUnion::Custom(tool)])
                .tool_choice(ToolChoice::auto()),
        )
        .await?;
    assert_eq!(
        message.stop_reason,
        Some(StopReason::ToolUse),
        "{message:?}"
    );
    let tool_use = message
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::ToolUse(call) => Some(call),
            _ => None,
        })
        .expect("response contains a tool_use block");
    assert_eq!(tool_use.name, "get_weather");
    assert_eq!(tool_use.input["city"], json!("Paris"));

    // Multimodal blocks are rejected with 400 on local text-only models and
    // surface through the SDK's typed `ApiError` (not a decode error).
    let image_block: ContentBlockParam = serde_json::from_value(json!({
        "type": "image",
        "source": { "type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo=" }
    }))
    .expect("valid image block");
    let err = client
        .messages()
        .create(user_params(
            MessageContentParam::Blocks(vec![
                ContentBlockParam::text("describe this"),
                image_block,
            ]),
            64,
        ))
        .await
        .expect_err("local image block must fail");
    match err {
        CallError::Api(api) => {
            assert_eq!(api.status().as_u16(), 400, "{api}");
            assert!(api.message().unwrap_or("").contains("image"), "{api}");
        }
        other => panic!("expected CallError::Api for image, got {other:?}"),
    }

    let document_block: ContentBlockParam = serde_json::from_value(json!({
        "type": "document",
        "source": { "type": "text", "media_type": "text/plain", "data": "attachment body" }
    }))
    .expect("valid document block");
    let err = client
        .messages()
        .create(user_params(
            MessageContentParam::Blocks(vec![document_block]),
            64,
        ))
        .await
        .expect_err("local document block must fail");
    match err {
        CallError::Api(api) => {
            assert_eq!(api.status().as_u16(), 400, "{api}");
            assert!(api.message().unwrap_or("").contains("document"), "{api}");
        }
        other => panic!("expected CallError::Api for document, got {other:?}"),
    }

    // `store` metadata alone (no non-empty `metadata.user_id`) stays stateless.
    assert!(
        client
            .messages()
            .create(user_params("hi", 64).extra_field("metadata", json!({ "user_id": "sdk-user" })))
            .await
            .is_ok()
    );

    fixture.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn official_anthropic_sdk_models_list_retrieve_and_pagination() {
    let fixture = fixture_with_engine("models", MockEngine::default()).await;
    let client = &fixture.client;

    // Load the model onto the worker so it appears in default visibility.
    client
        .messages()
        .create(user_params("load model", 32))
        .await
        .expect("chat to load model");

    let info = client
        .models()
        .retrieve(ModelRetrieveParams::new(MODEL))
        .await
        .expect("retrieve model");
    assert_eq!(info.id, MODEL);
    assert!(!info.display_name.is_empty());
    assert!(info.max_input_tokens.is_some());

    let full = client
        .models()
        .list(ModelListParams::new())
        .await
        .expect("list models");
    assert!(full.data.iter().any(|m| m.id == MODEL));
    assert!(!full.has_next_page());

    // Explicit after_id cursor: asking after the last model yields an empty tail page.
    let after = client
        .models()
        .list(ModelListParams::new().limit(1).after_id(MODEL))
        .await
        .expect("after_id list");
    assert!(after.data.iter().all(|m| m.id.as_str() > MODEL));

    let err = client
        .models()
        .retrieve(ModelRetrieveParams::new("missing-model-id"))
        .await
        .expect_err("unknown model should 404");
    match err {
        CallError::Api(api) => assert_eq!(api.status().as_u16(), 404),
        other => panic!("expected API error, got {other:?}"),
    }

    fixture.shutdown().await;
}
