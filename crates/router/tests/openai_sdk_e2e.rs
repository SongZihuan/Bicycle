//! End-to-end compatibility against the real `async-openai` HTTP client
//! (generated from the official OpenAI OpenAPI spec) over loopback TCP.

use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_openai::{
    Client,
    config::OpenAIConfig,
    error::OpenAIError,
    types::chat::{
        ChatCompletionRequestSystemMessageArgs, ChatCompletionRequestUserMessageArgs,
        ChatCompletionStreamOptions, ChatCompletionToolChoiceOption,
        CreateChatCompletionRequestArgs, FinishReason as SdkFinish, ResponseFormat,
        ToolChoiceOptions,
    },
    types::completions::CreateCompletionRequestArgs,
    types::embeddings::{CreateEmbeddingRequestArgs, EncodingFormat},
};
use bicycle_protocol::manifest::{ModelManifest, ModelSource, SourceKind};
use bicycle_router::{
    config::{RepoConfig, RouterConfig},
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
    engine::MockEngine,
    session::{Session, SessionConfig},
};
use tokio::sync::Mutex as AsyncMutex;
use tokio_stream::{StreamExt as _, wrappers::TcpListenerStream};

const MODEL: &str = "mock-model";

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-openai-sdk-{name}-{}-{nanos}",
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

fn install_repo_model(repo_root: &PathBuf) {
    let dir = repo_root.join("models").join(MODEL);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mock.gguf"), b"GGUF").unwrap();
    let manifest = ModelManifest {
        id: MODEL.into(),
        display_name: "Mock Model".into(),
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

struct Fixture {
    client: Client<OpenAIConfig>,
    worker: tokio::task::JoinHandle<Result<(), bicycle_worker_core::session::SessionError>>,
    server: tokio::task::JoinHandle<()>,
    dir: PathBuf,
}

impl Fixture {
    async fn shutdown(self) {
        self.worker.abort();
        self.server.abort();
        let _ = tokio::join!(self.worker, self.server);
        std::fs::remove_dir_all(self.dir).unwrap();
    }
}

async fn fixture(name: &str) -> Fixture {
    let dir = temp_dir(name);
    let repo_root = dir.join("repo");
    install_repo_model(&repo_root);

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

    let mut session_config = SessionConfig::new(format!("http://{addr}"), "phone-1", "", "Pixel");
    session_config.pairing_secret = pairing_secret;
    session_config.installed_models = vec![MODEL.into()];
    let session = Session::new(session_config, Box::new(MockEngine::default()));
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
            key: Some("sk-bicycle-sdk-test".into()),
            ..Default::default()
        },
        ..RouterConfig::default()
    };
    let repo = Arc::new(ModelRepository::open(dir.join("repo")).unwrap());
    let downloads = DownloadManager::new(repo.clone(), 1).unwrap();
    let app = build_router(AppState {
        config: Arc::new(config),
        repo,
        registry,
        workers: connections.clone(),
        scheduler: scheduler.clone(),
        pairing,
        api_keys: Arc::new(bicycle_router::control::api_keys::ApiKeyStore::in_memory()),
        sessions: Arc::new(SessionStore::open_in_memory().await.unwrap()),
        kb: std::sync::Arc::new(bicycle_router::kb::KbStore::open_in_memory().await.unwrap()),
        mcp: std::sync::Arc::new(bicycle_router::agent::mcp::McpManager::default()),
        audit: std::sync::Arc::new(
            bicycle_router::agent::audit::AuditLog::open_in_memory()
                .await
                .unwrap(),
        ),
        runtimes: Default::default(),
        downloads,
    });

    let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(http_listener, app).await.unwrap();
    });

    let config = OpenAIConfig::new()
        .with_api_base(format!("http://{http_addr}/v1"))
        .with_api_key("sk-bicycle-sdk-test");
    Fixture {
        client: Client::with_config(config),
        worker,
        server,
        dir,
    }
}

#[tokio::test]
async fn async_openai_sdk_end_to_end() -> Result<(), OpenAIError> {
    let fixture = fixture("sdk").await;
    let client = &fixture.client;

    // GET /v1/models
    let models = client.models().list().await?;
    assert_eq!(models.object, "list");
    assert_eq!(models.data.len(), 1);
    assert_eq!(models.data[0].id, MODEL);

    // POST /v1/chat/completions (non-streaming, with OpenAPI default no-ops)
    let response = client
        .chat()
        .create(
            CreateChatCompletionRequestArgs::default()
                .model(MODEL)
                .messages([
                    ChatCompletionRequestSystemMessageArgs::default()
                        .content("You are helpful.")
                        .build()
                        .unwrap()
                        .into(),
                    ChatCompletionRequestUserMessageArgs::default()
                        .content("hi")
                        .build()
                        .unwrap()
                        .into(),
                ])
                .response_format(ResponseFormat::Text)
                .tools(Vec::new())
                .tool_choice(ChatCompletionToolChoiceOption::Mode(
                    ToolChoiceOptions::None,
                ))
                .seed(-7_i64)
                .build()?,
        )
        .await?;
    assert_eq!(response.object, "chat.completion");
    assert_eq!(
        response.choices[0].message.content.as_deref(),
        Some("Hello from mock!")
    );
    assert_eq!(response.choices[0].finish_reason, Some(SdkFinish::Stop));
    let usage = response.usage.as_ref().unwrap();
    assert_eq!(usage.completion_tokens, 4);
    assert_eq!(usage.total_tokens, usage.prompt_tokens + 4);

    // POST /v1/chat/completions (SSE stream with include_usage)
    let mut stream = client
        .chat()
        .create_stream(
            CreateChatCompletionRequestArgs::default()
                .model(MODEL)
                .messages([ChatCompletionRequestUserMessageArgs::default()
                    .content("hi")
                    .build()
                    .unwrap()
                    .into()])
                .stream(true)
                .stream_options(ChatCompletionStreamOptions {
                    include_usage: Some(true),
                    include_obfuscation: None,
                })
                .build()?,
        )
        .await?;
    let mut streamed = String::new();
    let mut saw_finish = false;
    let mut usage = None;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        assert!(usage.is_none(), "usage chunk must be the final chunk");
        for choice in &chunk.choices {
            if let Some(text) = &choice.delta.content {
                streamed.push_str(text);
            }
            if choice.finish_reason.is_some() {
                saw_finish = true;
            }
        }
        if let Some(stats) = chunk.usage {
            assert!(saw_finish, "finish chunk must precede the usage chunk");
            assert!(chunk.choices.is_empty());
            usage = Some(stats);
        }
    }
    assert_eq!(streamed, "Hello from mock!");
    assert!(saw_finish);
    assert_eq!(usage.unwrap().completion_tokens, 4);

    // POST /v1/completions (non-streaming + SSE stream)
    let completion = client
        .completions()
        .create(
            CreateCompletionRequestArgs::default()
                .model(MODEL)
                .prompt("Say hello")
                .build()?,
        )
        .await?;
    assert_eq!(completion.choices[0].text, "Hello from mock!");

    let mut legacy_stream = client
        .completions()
        .create_stream(
            CreateCompletionRequestArgs::default()
                .model(MODEL)
                .prompt("Say hello")
                .stream(true)
                .stream_options(ChatCompletionStreamOptions {
                    include_usage: Some(true),
                    include_obfuscation: None,
                })
                .build()?,
        )
        .await?;
    let mut legacy_text = String::new();
    let mut legacy_usage = None;
    while let Some(chunk) = legacy_stream.next().await {
        let chunk = chunk?;
        for choice in &chunk.choices {
            legacy_text.push_str(&choice.text);
        }
        if let Some(stats) = chunk.usage {
            legacy_usage = Some(stats);
        }
    }
    assert_eq!(legacy_text, "Hello from mock!");
    let stats = legacy_usage.unwrap();
    assert_eq!(stats.completion_tokens, 4);
    assert_eq!(stats.total_tokens, stats.prompt_tokens + 4);

    // POST /v1/embeddings (float and base64)
    let embeddings = client
        .embeddings()
        .create(
            CreateEmbeddingRequestArgs::default()
                .model(MODEL)
                .input(["hi", "hello"])
                .build()?,
        )
        .await?;
    assert_eq!(embeddings.data.len(), 2);
    assert_eq!(embeddings.data[0].embedding.len(), 8);
    assert_eq!(embeddings.usage.total_tokens, 3);

    let base64_embeddings = client
        .embeddings()
        .create_base64(
            CreateEmbeddingRequestArgs::default()
                .model(MODEL)
                .input("hello")
                .encoding_format(EncodingFormat::Base64)
                .build()?,
        )
        .await?;
    assert_eq!(base64_embeddings.data[0].embedding.0.len(), 44);

    fixture.shutdown().await;
    Ok(())
}
