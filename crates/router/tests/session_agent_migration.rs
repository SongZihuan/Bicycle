//! Desktop session turns running on the `bicycle-llm` Agent engine.

mod common;

use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use bicycle_protocol::{
    config::LoadConfig,
    v1::{ChatMessage, FinishReason},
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
    conversations::{service::SessionRuntimes, store::SessionStore},
    state::AppState,
};
use bicycle_worker_core::{
    engine::{EmbedStats, Engine, EngineError, EngineToken, GenStart, GenStats, GenerateInput},
    session::{Session, SessionConfig},
};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tokio_stream::wrappers::TcpListenerStream;
use tower::ServiceExt;

const MODEL: &str = "mock-model";

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-session-agent-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct ScriptedEngine {
    loaded: Option<String>,
    replies: Arc<Mutex<VecDeque<String>>>,
    prompts: Arc<Mutex<Vec<Vec<ChatMessage>>>>,
}

impl Engine for ScriptedEngine {
    fn load(&mut self, model_id: &str, _config: &LoadConfig) -> Result<(), EngineError> {
        self.loaded = Some(model_id.to_owned());
        Ok(())
    }

    fn unload(&mut self) {
        self.loaded = None;
    }

    fn generate(
        &mut self,
        input: GenerateInput<'_>,
        abort: &AtomicBool,
        on_start: &mut dyn FnMut(GenStart),
        on_token: &mut dyn FnMut(EngineToken) -> bool,
    ) -> Result<GenStats, EngineError> {
        if self.loaded.as_deref() != Some(input.model_id) {
            return Err(EngineError::ModelMissing(input.model_id.to_owned()));
        }
        self.prompts.lock().unwrap().push(input.messages.to_vec());
        let text = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| "默认回复".to_owned());
        on_start(GenStart {
            prompt_tokens: 64,
            reused_tokens: 0,
        });
        let mut completion_tokens = 0u32;
        for (index, piece) in text.chars().enumerate() {
            if abort.load(Ordering::Relaxed) {
                return Err(EngineError::Cancelled);
            }
            if !on_token(EngineToken {
                token_id: index as u32 + 1,
                text: piece.to_string(),
            }) {
                break;
            }
            completion_tokens += 1;
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(GenStats {
            prompt_tokens: 64,
            completion_tokens,
            ttft_ms: 1.0,
            decode_ms: 2.0,
            finish_reason: FinishReason::Stop,
        })
    }

    fn embed(
        &mut self,
        _input: bicycle_worker_core::engine::EmbedInput<'_>,
        _abort: &AtomicBool,
    ) -> Result<EmbedStats, EngineError> {
        Err(EngineError::Unsupported("no embed"))
    }

    fn active_model(&self) -> Option<&str> {
        self.loaded.as_deref()
    }
}

struct Harness {
    app: axum::Router,
    token: String,
    sessions: Arc<SessionStore>,
    runtimes: SessionRuntimes,
    replies: Arc<Mutex<VecDeque<String>>>,
    prompts: Arc<Mutex<Vec<Vec<ChatMessage>>>>,
    dir: PathBuf,
    worker: tokio::task::JoinHandle<()>,
}

async fn harness(name: &str) -> Harness {
    let dir = temp_dir(name);
    common::install_repo_model(&dir.join("repo"), MODEL);

    let pairing = Arc::new(PairingManager::load_or_create(&dir, "Test-PC").unwrap());
    let token = pairing.identity().token.clone();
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

    let replies = Arc::new(Mutex::new(VecDeque::<String>::new()));
    let prompts = Arc::new(Mutex::new(Vec::<Vec<ChatMessage>>::new()));
    let engine = ScriptedEngine {
        loaded: None,
        replies: Arc::clone(&replies),
        prompts: Arc::clone(&prompts),
    };
    let mut session_config = SessionConfig::new(format!("http://{addr}"), "phone-1", "", "Pixel");
    session_config.pairing_secret = pairing_secret;
    session_config.installed_models = vec![MODEL.into()];
    let session = Session::new(session_config, Box::new(engine));
    let worker = tokio::spawn(async move {
        session.run().await.ok();
    });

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
            path: dir.join("repo"),
            max_size_gb: 1,
            local_dirs: Vec::new(),
        },
        ..RouterConfig::default()
    };
    std::fs::create_dir_all(config.data_dir.join("workspace")).unwrap();
    let sessions = Arc::new(SessionStore::open_in_memory().await.unwrap());
    let repo = Arc::new(ModelRepository::open(dir.join("repo")).unwrap());
    let downloads = DownloadManager::new(repo.clone(), 1).unwrap();
    let runtimes = SessionRuntimes::default();
    let app = build_router(AppState {
        config: Arc::new(config),
        repo,
        registry,
        workers: connections.clone(),
        scheduler: scheduler.clone(),
        pairing,
        api_keys: Arc::new(bicycle_router::control::access::api_keys::ApiKeyStore::in_memory()),
        sessions: sessions.clone(),
        kb: Arc::new(bicycle_kb::KbStore::open_in_memory().await.unwrap()),
        runtimes: runtimes.clone(),
        downloads,
    });

    Harness {
        app,
        token,
        sessions,
        runtimes,
        replies,
        prompts,
        dir,
        worker,
    }
}

impl Harness {
    async fn send(&self, session_id: &str, content: &str) -> Vec<Value> {
        let request = Request::builder()
            .method("POST")
            .uri(format!("/control/sessions/{session_id}/messages"))
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "content": content }).to_string()))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec())
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter(|data| *data != "[DONE]")
            .map(|data| serde_json::from_str(data).unwrap())
            .collect()
    }

    fn push_reply(&self, reply: &str) {
        self.replies.lock().unwrap().push_back(reply.to_owned());
    }

    fn prompt_texts(&self) -> Vec<String> {
        self.prompts
            .lock()
            .unwrap()
            .iter()
            .map(|msgs| {
                msgs.iter()
                    .map(|m| m.content.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect()
    }

    fn cleanup(self) {
        self.worker.abort();
        std::fs::remove_dir_all(self.dir).unwrap();
    }
}

fn sse_tokens(events: &[Value]) -> String {
    events
        .iter()
        .filter(|e| e["type"] == "token")
        .map(|e| e["text"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn tool_profile_emits_tool_events_and_never_leaks_envelope_json() {
    let h = harness("tools").await;
    std::fs::write(
        h.dir.join("workspace/notes.txt"),
        "项目密钥是 7391\n普通说明文字。\n",
    )
    .unwrap();

    let session = h.sessions.create(MODEL, "tool-chat").await.unwrap();
    assert!(
        h.sessions
            .set_agent(&session.id, Some("tools"))
            .await
            .unwrap()
    );

    h.push_reply(r#"{"action":"tool","name":"read_file","arguments":{"path":"notes.txt"}}"#);
    h.push_reply(r#"{"action":"final","content":"文件里的密钥是 7391。"}"#);

    let events = h.send(&session.id, "读一下 notes.txt 里的密钥").await;
    let tool_calls: Vec<_> = events.iter().filter(|e| e["type"] == "tool_call").collect();
    let tool_results: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "tool_result")
        .collect();
    assert_eq!(tool_calls.len(), 1, "{events:?}");
    assert_eq!(tool_calls[0]["name"], "read_file");
    assert_eq!(tool_results.len(), 1, "{events:?}");
    assert_eq!(tool_results[0]["ok"], true);
    assert!(tool_results[0]["output"].as_str().unwrap().contains("7391"));

    let answer = sse_tokens(&events);
    assert_eq!(answer, "文件里的密钥是 7391。");
    assert!(!answer.contains("action"), "{answer}");
    assert_eq!(events.iter().filter(|e| e["type"] == "started").count(), 1);

    let stored = h.sessions.messages(&session.id).await.unwrap();
    assert_eq!(stored.len(), 2);
    assert_eq!(stored[1].content, "文件里的密钥是 7391。");
    assert_eq!(stored[1].status.as_str(), "complete");
    let trace: Value = serde_json::from_str(stored[1].tool_trace.as_deref().unwrap()).unwrap();
    assert_eq!(trace[0]["name"], "read_file");
    assert_eq!(trace[0]["arguments"]["path"], "notes.txt");
    assert_eq!(trace[0]["ok"], true);
    assert!(trace[0]["output"].as_str().unwrap().contains("7391"));

    // Second turn reuses the cached Agent whose context carries the folded
    // evidence card from turn 1's file read.
    h.push_reply(r#"{"action":"final","content":"刚才查到的是 7391。"}"#);
    let events2 = h.send(&session.id, "再确认一次密钥").await;
    assert_eq!(sse_tokens(&events2), "刚才查到的是 7391。");
    let all_prompts = h.prompt_texts();
    let turn2_prompt = all_prompts.last().unwrap();
    assert!(
        turn2_prompt.contains("7391"),
        "turn-2 prompt should retain evidence from turn 1: {turn2_prompt}"
    );

    h.cleanup();
}

#[tokio::test]
async fn plain_chat_reuses_cached_context_and_rehydrates_from_db() {
    let h = harness("plain").await;
    let session = h.sessions.create(MODEL, "plain-chat").await.unwrap();

    h.push_reply("我喜欢蓝色");
    let e1 = h.send(&session.id, "记住：我喜欢蓝色").await;
    assert_eq!(sse_tokens(&e1), "我喜欢蓝色");
    assert!(!e1.iter().any(|e| e["type"] == "tool_call"));

    h.push_reply("你喜欢蓝色");
    let e2 = h.send(&session.id, "我喜欢什么颜色？").await;
    assert_eq!(sse_tokens(&e2), "你喜欢蓝色");
    let prompts = h.prompt_texts();
    assert!(prompts[1].contains("记住：我喜欢蓝色"), "{}", prompts[1]);
    assert!(prompts[1].contains("我喜欢蓝色"), "{}", prompts[1]);

    // Drop the in-memory cached Agent (e.g. eviction or model switch) and
    // verify durable history still hydrates the conversation.
    h.runtimes.forget_agent(&session.id).await;
    h.push_reply("蓝色");
    let e3 = h.send(&session.id, "再说一次颜色").await;
    assert_eq!(sse_tokens(&e3), "蓝色");
    let prompts = h.prompt_texts();
    assert!(prompts.last().unwrap().contains("记住：我喜欢蓝色"));
    assert!(prompts.last().unwrap().contains("你喜欢蓝色"));

    h.cleanup();
}

#[tokio::test]
async fn explicitly_allowed_edit_file_runs_in_session_sandbox_and_saves_clean_reply() {
    let h = harness("edit").await;
    std::fs::write(
        h.dir.join("workspace/config.yaml"),
        "port: 8080\ntimeout: 30\n",
    )
    .unwrap();

    // Create a custom profile that explicitly opts into edit_file.
    let request = Request::builder()
        .method("POST")
        .uri("/control/agents")
        .header(header::AUTHORIZATION, format!("Bearer {}", h.token))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "name": "文件编辑助手",
                "max_tool_rounds": 3,
                "allowed_tools": ["read_file", "edit_file"],
            })
            .to_string(),
        ))
        .unwrap();
    let response = h.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let profile: Value = serde_json::from_slice(&bytes).unwrap();
    let agent_id = profile["id"].as_str().unwrap().to_owned();

    let session = h.sessions.create(MODEL, "edit-chat").await.unwrap();
    assert!(
        h.sessions
            .set_agent(&session.id, Some(&agent_id))
            .await
            .unwrap()
    );

    h.push_reply(
        r#"{"action":"tool","name":"edit_file","arguments":{"path":"config.yaml","old_text":"port: 8080","new_text":"port: 9090"}}"#,
    );
    h.push_reply(r#"{"action":"final","content":"已把端口改为 9090。"}"#);

    let events = h.send(&session.id, "把 config.yaml 的端口改成 9090").await;
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "tool_call" && e["name"] == "edit_file"),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "tool_result" && e["name"] == "edit_file" && e["ok"] == true),
        "{events:?}"
    );
    assert_eq!(sse_tokens(&events), "已把端口改为 9090。");
    assert_eq!(
        std::fs::read_to_string(h.dir.join("workspace/config.yaml")).unwrap(),
        "port: 9090\ntimeout: 30\n"
    );
    let stored = h.sessions.messages(&session.id).await.unwrap();
    assert_eq!(stored[1].content, "已把端口改为 9090。");

    h.cleanup();
}

#[tokio::test]
async fn slash_init_creates_agents_md_and_applies_rules_to_next_turn() {
    let h = harness("init").await;
    let ws = h.dir.join("workspace");
    std::fs::write(
        ws.join("Cargo.toml"),
        "[package]\nname = \"pc-demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("src/lib.rs"), "pub fn one() -> u8 { 1 }\n").unwrap();

    let session = h.sessions.create(MODEL, "init-chat").await.unwrap();
    h.push_reply(
        "# pc-demo 规则\n\n## 项目概览\npc-demo Rust 工程。\n\n## 构建与测试命令\n- cargo test\n\n## 编码与协作约定\n- 小步修改。",
    );

    let events = h.send(&session.id, "/init").await;
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "finished" && e["finish_reason"] == "stop"),
        "{events:?}"
    );
    let saved = events
        .iter()
        .find(|e| e["type"] == "saved")
        .expect("saved event");
    assert!(saved["user_message_id"].is_i64() && saved["assistant_message_id"].is_i64());
    assert!(events.iter().all(|e| e["type"] != "error"), "{events:?}");

    let streamed = sse_tokens(&events);
    assert!(
        streamed.contains("已自动创建") && streamed.contains("pc-demo 规则"),
        "{streamed}"
    );
    let on_disk = std::fs::read_to_string(ws.join("AGENTS.md")).unwrap();
    assert!(
        on_disk.contains("cargo test") && on_disk.contains("pc-demo"),
        "{on_disk}"
    );

    let stored = h.sessions.messages(&session.id).await.unwrap();
    assert_eq!(stored.len(), 2, "one user + one assistant persisted");
    assert_eq!(stored[0].content, "/init");
    assert_eq!(stored[1].content, streamed);

    // A second plain `/init` without force must not overwrite or spend tokens.
    let prompts_before = h.prompts.lock().unwrap().len();
    let events_skip = h.send(&session.id, "/init").await;
    assert!(
        sse_tokens(&events_skip).contains("未修改"),
        "{events_skip:?}"
    );
    assert_eq!(h.prompts.lock().unwrap().len(), prompts_before);

    // Next normal turn in the same session uses the new rules in its prompt.
    h.push_reply("你好，我已遵守规则。");
    let events_next = h.send(&session.id, "你好").await;
    assert_eq!(sse_tokens(&events_next), "你好，我已遵守规则。");
    let last_prompt = h.prompt_texts().into_iter().last().unwrap();
    assert!(last_prompt.contains("pc-demo 规则"), "{last_prompt}");
    assert!(last_prompt.contains("AGENTS.md"), "{last_prompt}");

    h.cleanup();
}
