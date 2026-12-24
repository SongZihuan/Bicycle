//! Full-stack loopback tests: OpenAI tool calling through the envelope
//! protocol (`tools` → grammar → parsed `tool_calls`).

mod common;

use common::{ScriptedEngine, install_repo_model, wait_for};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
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
        "bicycle-tools-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn post(app: &Router, uri: &str, body: Value) -> (StatusCode, String) {
    let request = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, "Bearer test-key");
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

struct Fixture {
    app: Router,
    dir: PathBuf,
}

/// Boot a router with one loopback worker whose engine replays `reply`.
async fn fixture(name: &str, reply: &[&str]) -> Fixture {
    fixture_with_engine(name, MockEngine::new(reply.iter().copied())).await
}

async fn fixture_with_engine(name: &str, engine: impl Engine + 'static) -> Fixture {
    let dir = temp_dir(name);
    let repo_root = dir.join("repo");
    install_repo_model(&repo_root, MODEL);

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
    let session = Session::new(session_config, Box::new(engine));
    let _worker = tokio::spawn(session.run());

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
        api_keys: Arc::new(bicycle_router::control::access::api_keys::ApiKeyStore::in_memory()),
        sessions: Arc::new(SessionStore::open_in_memory().await.unwrap()),
        runtimes: Default::default(),
        downloads,
        kb: Arc::new(bicycle_kb::KbStore::open_in_memory().await.unwrap()),
    });
    Fixture { app, dir }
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
async fn tool_envelope_becomes_openai_tool_calls() {
    let Fixture { app, dir, .. } = fixture(
        "call",
        &[r#"{"action":"tool","name":"read_file","arguments":{"path":"notes.txt"}}"#],
    )
    .await;

    let (status, body) = post(
        &app,
        "/v1/chat/completions",
        json!({
            "model": MODEL,
            "messages": [{ "role": "user", "content": "帮我看看 notes.txt" }],
            "tools": read_file_tool()
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let response: Value = serde_json::from_str(&body).unwrap();
    let choice = &response["choices"][0];
    assert_eq!(choice["finish_reason"], "tool_calls");
    assert!(choice["message"]["content"].is_null());
    let call = &choice["message"]["tool_calls"][0];
    assert_eq!(call["type"], "function");
    assert_eq!(call["function"]["name"], "read_file");
    assert_eq!(call["function"]["arguments"], r#"{"path":"notes.txt"}"#);
    assert!(call["id"].as_str().unwrap().starts_with("call_"));

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn final_envelope_is_unwrapped_into_content() {
    let Fixture { app, dir, .. } = fixture(
        "final",
        &[r#"{"action":"final","content":"年假是 10 天。"}"#],
    )
    .await;

    let (status, body) = post(
        &app,
        "/v1/chat/completions",
        json!({
            "model": MODEL,
            "messages": [{ "role": "user", "content": "年假有几天？" }],
            "tools": read_file_tool()
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let response: Value = serde_json::from_str(&body).unwrap();
    let choice = &response["choices"][0];
    assert_eq!(choice["finish_reason"], "stop");
    assert_eq!(choice["message"]["content"], "年假是 10 天。");
    assert!(choice["message"].get("tool_calls").is_none());

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn streaming_tool_turn_is_replayed_as_sse() {
    let Fixture { app, dir, .. } = fixture(
        "stream",
        &[r#"{"action":"tool","name":"read_file","arguments":{"path":"a.txt"}}"#],
    )
    .await;

    let (status, body) = post(
        &app,
        "/v1/chat/completions",
        json!({
            "model": MODEL,
            "messages": [{ "role": "user", "content": "读文件" }],
            "tools": read_file_tool(),
            "stream": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains(r#""tool_calls""#), "{body}");
    assert!(body.contains(r#""finish_reason":"tool_calls""#), "{body}");
    assert!(body.trim_end().ends_with("[DONE]"), "{body}");

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn auto_execute_returns_the_final_answer() {
    let Fixture { app, dir, .. } = fixture(
        "auto-final",
        &[r#"{"action":"final","content":"工作区里有 notes.txt。"}"#],
    )
    .await;

    let (status, body) = post(
        &app,
        "/v1/chat/completions",
        json!({
            "model": MODEL,
            "messages": [{ "role": "user", "content": "工作区里有什么？" }],
            "tools": read_file_tool(),
            "auto_execute_tools": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let response: Value = serde_json::from_str(&body).unwrap();
    let choice = &response["choices"][0];
    assert_eq!(choice["finish_reason"], "stop");
    assert_eq!(choice["message"]["content"], "工作区里有 notes.txt。");
    assert!(choice["message"].get("tool_calls").is_none());

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn auto_execute_no_longer_runs_tools_in_the_router() {
    let Fixture { app, dir, .. } = fixture(
        "auto-tool",
        &[r#"{"action":"tool","name":"read_file","arguments":{"path":"notes.txt"}}"#],
    )
    .await;
    std::fs::create_dir_all(dir.join("workspace")).unwrap();
    std::fs::write(dir.join("workspace").join("notes.txt"), "年假 10 天").unwrap();

    let (status, body) = post(
        &app,
        "/v1/chat/completions",
        json!({
            "model": MODEL,
            "messages": [{ "role": "user", "content": "读文件" }],
            "tools": read_file_tool(),
            "auto_execute_tools": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let response: Value = serde_json::from_str(&body).unwrap();
    let choice = &response["choices"][0];
    // The router is a provider: the tool call goes back to the caller, which
    // is now the standalone agent's job.
    assert_eq!(choice["finish_reason"], "tool_calls");
    assert_eq!(
        choice["message"]["tool_calls"][0]["function"]["name"],
        "read_file"
    );

    std::fs::remove_dir_all(dir).ok();
}

/// Parse SSE `data:` payloads into OpenAI chunks and assert `[DONE]` terminates.
fn parse_sse_chunks(body: &str) -> Vec<bicycle_protocol::openai::ChatCompletionChunk> {
    let mut chunks = Vec::new();
    let mut done = false;
    for line in body.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data == "[DONE]" {
            done = true;
        } else {
            assert!(!done, "chunk after [DONE]: {data}");
            chunks.push(serde_json::from_str(data).expect("valid ChatCompletionChunk JSON"));
        }
    }
    assert!(done, "stream must end with [DONE]: {body}");
    chunks
}

#[tokio::test]
async fn stream_replays_final_answer_with_usage() {
    let Fixture { app, dir, .. } = fixture_with_engine(
        "stream-final",
        ScriptedEngine::new(&[r#"{"action":"final","content":"读完了，年假 10 天。"}"#]),
    )
    .await;

    let (status, body) = post(
        &app,
        "/v1/chat/completions",
        json!({
            "model": MODEL,
            "messages": [{ "role": "user", "content": "总结一下" }],
            "tools": read_file_tool(),
            "stream": true,
            "stream_options": { "include_usage": true }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let chunks = parse_sse_chunks(&body);
    assert_eq!(chunks.len(), 4, "role + content + finish + usage: {body}");
    assert_eq!(
        chunks[0].choices[0].delta.role,
        Some(bicycle_protocol::openai::Role::Assistant)
    );
    assert_eq!(
        chunks[1].choices[0].delta.content.as_deref(),
        Some("读完了，年假 10 天。")
    );
    assert_eq!(
        chunks[2].choices[0].finish_reason,
        Some(bicycle_protocol::openai::FinishReason::Stop)
    );
    assert!(chunks[3].choices.is_empty());
    let usage = chunks[3].usage.as_ref().expect("final usage chunk");
    assert!(usage.prompt_tokens > 0 && usage.completion_tokens > 0);
    assert_eq!(
        usage.total_tokens,
        usage.prompt_tokens + usage.completion_tokens
    );

    // The envelope JSON never leaks.
    assert!(!body.contains(r#""action""#), "{body}");

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn stream_returns_http_error_when_generation_fails() {
    let engine = MockEngine::new(["unused"]).failing("worker exploded");
    let Fixture { app, dir, .. } = fixture_with_engine("auto-stream-fail", engine).await;

    let (status, body) = post(
        &app,
        "/v1/chat/completions",
        json!({
            "model": MODEL,
            "messages": [{ "role": "user", "content": "hi" }],
            "tools": read_file_tool(),
            "stream": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let error: Value = serde_json::from_str(&body).expect("JSON error body, not SSE");
    assert!(error["error"]["message"].is_string(), "{error}");
    assert!(!body.contains("data:"), "{body}");

    std::fs::remove_dir_all(dir).ok();
}

fn read_file_tool_anthropic() -> Value {
    json!([{
        "name": "read_file",
        "description": "读取工作区内的一个文件",
        "input_schema": {
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"]
        }
    }])
}

#[tokio::test]
async fn anthropic_tool_envelope_becomes_tool_use() {
    let Fixture { app, dir, .. } = fixture(
        "anthropic-call",
        &[r#"{"action":"tool","name":"read_file","arguments":{"path":"notes.txt"}}"#],
    )
    .await;

    let (status, body) = post(
        &app,
        "/v1/messages",
        json!({
            "model": MODEL,
            "max_tokens": 64,
            "messages": [{ "role": "user", "content": "帮我看看 notes.txt" }],
            "tools": read_file_tool_anthropic()
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let response: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(response["stop_reason"], "tool_use");
    let block = &response["content"][0];
    assert_eq!(block["type"], "tool_use");
    assert_eq!(block["name"], "read_file");
    assert_eq!(block["input"]["path"], "notes.txt");
    assert!(block["id"].as_str().unwrap().starts_with("toolu_"));

    // Streaming replays the same decision as a tool_use block.
    let (status, body) = post(
        &app,
        "/v1/messages",
        json!({
            "model": MODEL,
            "max_tokens": 64,
            "messages": [{ "role": "user", "content": "帮我看看 notes.txt" }],
            "tools": read_file_tool_anthropic(),
            "stream": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains(r#""type":"tool_use""#), "{body}");
    assert!(body.contains(r#""type":"input_json_delta""#), "{body}");
    assert!(body.contains(r#""stop_reason":"tool_use""#), "{body}");
    assert!(body.contains("event: message_stop"), "{body}");
    assert!(!body.contains("[DONE]"), "{body}");

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn anthropic_final_envelope_is_text() {
    let Fixture { app, dir, .. } = fixture(
        "anthropic-final",
        &[r#"{"action":"final","content":"年假是 10 天。"}"#],
    )
    .await;
    let (status, body) = post(
        &app,
        "/v1/messages",
        json!({
            "model": MODEL,
            "max_tokens": 64,
            "messages": [{ "role": "user", "content": "年假有几天？" }],
            "tools": read_file_tool_anthropic()
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let response: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(response["stop_reason"], "end_turn");
    assert_eq!(response["content"][0]["type"], "text");
    assert_eq!(response["content"][0]["text"], "年假是 10 天。");

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn anthropic_tool_history_is_accepted() {
    let Fixture { app, dir, .. } = fixture("anthropic-history", &["plain answer"]).await;
    let (status, body) = post(
        &app,
        "/v1/messages",
        json!({
            "model": MODEL,
            "max_tokens": 64,
            "messages": [
                { "role": "user", "content": "读 notes.txt" },
                { "role": "assistant", "content": [
                    { "type": "tool_use", "id": "toolu_1", "name": "read_file", "input": { "path": "notes.txt" } }
                ]},
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "toolu_1", "content": "文件内容" }
                ]},
                { "role": "user", "content": "总结一下" }
            ],
            "tools": read_file_tool_anthropic()
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let response: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(response["content"][0]["text"], "plain answer");

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn tool_history_is_accepted_and_invalid_requests_are_rejected() {
    let Fixture { app, dir, .. } = fixture("history", &["plain answer"]).await;

    // An assistant tool call and its tool result replay as plain history.
    let (status, body) = post(
        &app,
        "/v1/chat/completions",
        json!({
            "model": MODEL,
            "messages": [
                { "role": "user", "content": "读 notes.txt" },
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "read_file", "arguments": "{\"path\":\"notes.txt\"}" }
                    }]
                },
                { "role": "tool", "tool_call_id": "call_1", "content": "文件内容" },
                { "role": "user", "content": "总结一下" }
            ]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let response: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(response["choices"][0]["message"]["content"], "plain answer");

    // Malformed tools.
    let (status, _) = post(
        &app,
        "/v1/chat/completions",
        json!({
            "model": MODEL,
            "messages": [{ "role": "user", "content": "x" }],
            "tools": { "not": "an array" }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Tools and response_format together are ambiguous.
    let (status, _) = post(
        &app,
        "/v1/chat/completions",
        json!({
            "model": MODEL,
            "messages": [{ "role": "user", "content": "x" }],
            "tools": read_file_tool(),
            "response_format": { "type": "json_object" }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // JSON mode is accepted on its own.
    let (status, body) = post(
        &app,
        "/v1/chat/completions",
        json!({
            "model": MODEL,
            "messages": [{ "role": "user", "content": "输出 JSON" }],
            "response_format": { "type": "json_object" }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    std::fs::remove_dir_all(dir).ok();
}

const MULTI_ENVELOPE: &str = r#"{"action":"tool","calls":[{"name":"read_file","arguments":{"path":"src/a.rs"}},{"name":"read_file","arguments":{"path":"src/b.rs"}}]}"#;

fn char_pieces(text: &str) -> Vec<String> {
    text.chars().map(|c| c.to_string()).collect()
}

#[tokio::test]
async fn parallel_tool_calls_multi_nonstream_and_parallel_flag() {
    // Default (parallel allowed): two tool_calls.
    let Fixture { app, dir, .. } = fixture("multi-nonstream", &[MULTI_ENVELOPE]).await;
    let (status, body) = post(
        &app,
        "/v1/chat/completions",
        json!({
            "model": MODEL,
            "messages": [{"role": "user", "content": "read both files"}],
            "tools": read_file_tool(),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reply: Value = serde_json::from_str(&body).unwrap();
    let calls = reply["choices"][0]["message"]["tool_calls"]
        .as_array()
        .expect("tool_calls array");
    assert_eq!(calls.len(), 2, "{reply}");
    assert_eq!(reply["choices"][0]["finish_reason"], "tool_calls");
    let paths: Vec<String> = calls
        .iter()
        .map(|c| {
            let args: Value =
                serde_json::from_str(c["function"]["arguments"].as_str().unwrap()).unwrap();
            args["path"].as_str().unwrap().to_owned()
        })
        .collect();
    assert_eq!(paths, vec!["src/a.rs", "src/b.rs"]);
    std::fs::remove_dir_all(dir).ok();

    // `parallel_tool_calls: false` truncates to the first call.
    let Fixture { app, dir, .. } = fixture("multi-serial", &[MULTI_ENVELOPE]).await;
    let (status, body) = post(
        &app,
        "/v1/chat/completions",
        json!({
            "model": MODEL,
            "messages": [{"role": "user", "content": "read both files"}],
            "tools": read_file_tool(),
            "parallel_tool_calls": false,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reply: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        reply["choices"][0]["message"]["tool_calls"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "{reply}"
    );
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn parallel_tool_calls_stream_emits_incremental_indexed_deltas() {
    let engine =
        MockEngine::new(char_pieces(MULTI_ENVELOPE)).slow(std::time::Duration::from_millis(1));
    let Fixture { app, dir, .. } = fixture_with_engine("multi-stream", engine).await;

    let (status, body) = post(
        &app,
        "/v1/chat/completions",
        json!({
            "model": MODEL,
            "messages": [{"role": "user", "content": "read both"}],
            "tools": read_file_tool(),
            "stream": true,
            "stream_options": {"include_usage": true},
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.contains(r#""action""#), "envelope leaked: {body}");
    let chunks = parse_sse_chunks(&body);
    assert_eq!(
        chunks[0].choices[0].delta.role,
        Some(bicycle_protocol::openai::Role::Assistant)
    );
    let finish_idx = chunks
        .iter()
        .position(|c| c.choices.iter().any(|ch| ch.finish_reason.is_some()))
        .expect("finish chunk");
    assert_eq!(
        chunks[finish_idx].choices[0].finish_reason,
        Some(bicycle_protocol::openai::FinishReason::ToolCalls)
    );
    assert!(
        chunks[finish_idx + 1].usage.is_some(),
        "usage after finish: {body}"
    );

    // Accumulate tool deltas by index.
    let mut names: std::collections::BTreeMap<u32, String> = Default::default();
    let mut args: std::collections::BTreeMap<u32, String> = Default::default();
    let mut arg_delta_chunks = 0;
    let mut ids: std::collections::BTreeMap<u32, String> = Default::default();
    for chunk in &chunks {
        for call in chunk
            .choices
            .iter()
            .flat_map(|c| c.delta.tool_calls.iter().flatten())
        {
            if let Some(id) = &call.id {
                ids.insert(call.index, id.clone());
            }
            if let Some(function) = &call.function {
                if let Some(name) = &function.name {
                    names.insert(call.index, name.clone());
                }
                if let Some(delta) = &function.arguments
                    && !delta.is_empty()
                {
                    arg_delta_chunks += 1;
                    args.entry(call.index).or_default().push_str(delta);
                }
            }
        }
    }
    assert!(
        arg_delta_chunks > 10,
        "expected incremental arg fragments, got {arg_delta_chunks}: {body}"
    );
    assert_eq!(names.get(&0).map(String::as_str), Some("read_file"));
    assert_eq!(names.get(&1).map(String::as_str), Some("read_file"));
    assert!(ids[&0] != ids[&1], "distinct tool call ids");
    assert_eq!(
        serde_json::from_str::<Value>(&args[&0]).unwrap(),
        json!({"path": "src/a.rs"})
    );
    assert_eq!(
        serde_json::from_str::<Value>(&args[&1]).unwrap(),
        json!({"path": "src/b.rs"})
    );

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn anthropic_parallel_tool_stream_emits_indexed_blocks() {
    let engine =
        MockEngine::new(char_pieces(MULTI_ENVELOPE)).slow(std::time::Duration::from_millis(1));
    let Fixture { app, dir, .. } = fixture_with_engine("anth-multi-stream", engine).await;

    // Non-stream first with a fresh fixture (one reply per engine instance).
    let Fixture {
        app: app2,
        dir: dir2,
        ..
    } = fixture("anth-multi-nonstream", &[MULTI_ENVELOPE]).await;
    let (status, body) = post(
        &app2,
        "/v1/messages",
        json!({
            "model": MODEL,
            "max_tokens": 512,
            "messages": [{"role": "user", "content": "read both"}],
            "tools": read_file_tool_anthropic(),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reply: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(reply["stop_reason"], "tool_use", "{reply}");
    let blocks = reply["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 2, "{reply}");
    assert_eq!(blocks[0]["type"], "tool_use");
    assert_eq!(blocks[1]["type"], "tool_use");
    std::fs::remove_dir_all(dir2).ok();

    let (status, body) = post(
        &app,
        "/v1/messages",
        json!({
            "model": MODEL,
            "max_tokens": 512,
            "messages": [{"role": "user", "content": "read both"}],
            "tools": read_file_tool_anthropic(),
            "stream": true,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        !body.contains("[DONE]"),
        "Anthropic SSE must not send [DONE]: {body}"
    );
    assert!(body.contains("event: message_stop"), "{body}");
    assert!(body.contains(r#""stop_reason":"tool_use""#), "{body}");

    let mut starts: Vec<(i64, String, String)> = Vec::new();
    let mut partial: std::collections::BTreeMap<i64, String> = Default::default();
    for line in body.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let value: Value = serde_json::from_str(data.trim()).unwrap();
        match value["type"].as_str().unwrap_or("") {
            "content_block_start" => {
                let idx = value["index"].as_i64().unwrap();
                assert_eq!(value["content_block"]["type"], "tool_use");
                starts.push((
                    idx,
                    value["content_block"]["id"].as_str().unwrap().to_owned(),
                    value["content_block"]["name"].as_str().unwrap().to_owned(),
                ));
            }
            "content_block_delta" if value["delta"]["type"] == "input_json_delta" => {
                let idx = value["index"].as_i64().unwrap();
                partial
                    .entry(idx)
                    .or_default()
                    .push_str(value["delta"]["partial_json"].as_str().unwrap());
            }
            _ => {}
        }
    }
    assert_eq!(starts.len(), 2, "{body}");
    assert_eq!(starts[0].0, 0);
    assert_eq!(starts[1].0, 1);
    assert_ne!(starts[0].1, starts[1].1);
    assert_eq!(
        serde_json::from_str::<Value>(&partial[&0]).unwrap(),
        json!({"path": "src/a.rs"})
    );
    assert_eq!(
        serde_json::from_str::<Value>(&partial[&1]).unwrap(),
        json!({"path": "src/b.rs"})
    );

    std::fs::remove_dir_all(dir).ok();
}
