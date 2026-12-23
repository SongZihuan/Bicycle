//! End-to-end tests for external upstream routing and cross-protocol relay
//! against an in-process mock OpenAI / Anthropic upstream server.

mod common;

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex as StdMutex},
};

use axum::{
    Json, Router as AxumRouter,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, Request, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get as axum_get, post as axum_post},
};
use bicycle_router::{
    api::build_router,
    config::{RepoConfig, RouterConfig, UpstreamKind, UpstreamProvider},
    control::access::api_keys::ApiKeyStore,
    control::access::pairing::PairingManager,
    control::models::downloader::DownloadManager,
    control::models::repo::ModelRepository,
    control::nodes::registry::DeviceRegistry,
    control::nodes::scheduler::Scheduler,
    control::nodes::worker_link::ConnectionManager,
    conversations::store::SessionStore,
    state::AppState,
};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tower::ServiceExt;

use common::{install_repo_model, temp_dir};

const LOCAL_MODEL: &str = "local-only-model";

#[derive(Debug, Clone)]
struct RecordedRequest {
    path: String,
    headers: BTreeMap<String, String>,
    body: Value,
}

#[derive(Clone, Default)]
struct MockUpstreamState {
    requests: Arc<StdMutex<Vec<RecordedRequest>>>,
}

impl MockUpstreamState {
    fn record(&self, path: &str, headers: &HeaderMap, body: &Value) {
        let headers = headers
            .iter()
            .filter_map(|(k, v)| {
                v.to_str()
                    .ok()
                    .map(|v| (k.as_str().to_owned(), v.to_owned()))
            })
            .collect();
        self.requests.lock().unwrap().push(RecordedRequest {
            path: path.to_owned(),
            headers,
            body: body.clone(),
        });
    }

    fn last(&self, path: &str) -> RecordedRequest {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|r| r.path == path)
            .cloned()
            .unwrap_or_else(|| panic!("no recorded request for {path}"))
    }
}

fn sse_response(body: String) -> Response {
    (
        [(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")],
        body,
    )
        .into_response()
}

fn wants_tool(body: &Value) -> bool {
    body.to_string().contains("use_tool")
}

async fn openai_chat(
    State(state): State<MockUpstreamState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.record("/v1/chat/completions", &headers, &body);
    let model = body["model"].as_str().unwrap_or("openai-model").to_owned();
    let stream = body["stream"].as_bool().unwrap_or(false);
    let tool = wants_tool(&body);
    if stream {
        let chunk = |delta: Value, finish: Value| {
            format!(
                "data: {}\n\n",
                json!({
                    "id": "chatcmpl-up1", "object": "chat.completion.chunk",
                    "created": 1700000000u64, "model": model,
                    "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]
                })
            )
        };
        let mut sse = String::new();
        sse.push_str(&chunk(json!({"role": "assistant"}), Value::Null));
        if tool {
            sse.push_str(&chunk(
                json!({"tool_calls": [{"index": 0, "id": "call_up1", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\":"}}]}),
                Value::Null,
            ));
            sse.push_str(&chunk(
                json!({"tool_calls": [{"index": 0, "function": {"arguments": "\"Paris\"}"}}]}),
                Value::Null,
            ));
            sse.push_str(&chunk(json!({}), json!("tool_calls")));
        } else {
            sse.push_str(&chunk(json!({"content": "hello "}), Value::Null));
            sse.push_str(&chunk(json!({"content": "from openai"}), Value::Null));
            sse.push_str(&chunk(json!({}), json!("stop")));
        }
        sse.push_str(&format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({
                "id": "chatcmpl-up1", "object": "chat.completion.chunk", "created": 1700000000u64,
                "model": model, "choices": [], "usage": {"prompt_tokens": 9, "completion_tokens": 5, "total_tokens": 14}
            })
        ));
        return sse_response(sse);
    }

    let message = if tool {
        json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": "call_up1", "type": "function",
                "function": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}
            }]
        })
    } else {
        json!({"role": "assistant", "content": "hello from openai"})
    };
    let finish = if tool { "tool_calls" } else { "stop" };
    Json(json!({
        "id": "chatcmpl-up1", "object": "chat.completion", "created": 1700000000u64,
        "model": model,
        "choices": [{"index": 0, "message": message, "finish_reason": finish}],
        "usage": {"prompt_tokens": 9, "completion_tokens": 5, "total_tokens": 14}
    }))
    .into_response()
}

fn anthropic_sse(model: &str, tool: bool) -> String {
    let mut sse = format!(
        "event: message_start\ndata: {}\n\n",
        json!({"type": "message_start", "message": {"id": "msg_up1", "type": "message", "role": "assistant", "model": model, "content": [], "stop_reason": null, "usage": {"input_tokens": 12, "output_tokens": 1}}})
    );
    if tool {
        sse.push_str(&format!(
            "event: content_block_start\ndata: {}\n\n",
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "toolu_up1", "name": "get_weather", "input": {}}})
        ));
        sse.push_str(&format!(
            "event: content_block_delta\ndata: {}\n\n",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"city\":\"Lyon\"}"}})
        ));
        sse.push_str(
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        );
        sse.push_str(&format!(
            "event: message_delta\ndata: {}\n\n",
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use", "stop_sequence": null}, "usage": {"output_tokens": 11}})
        ));
    } else {
        sse.push_str(&format!(
            "event: content_block_start\ndata: {}\n\n",
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}})
        ));
        for piece in ["hi ", "from claude"] {
            sse.push_str(&format!(
                "event: content_block_delta\ndata: {}\n\n",
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": piece}})
            ));
        }
        sse.push_str(
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        );
        sse.push_str(&format!(
            "event: message_delta\ndata: {}\n\n",
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null}, "usage": {"output_tokens": 6}})
        ));
    }
    sse.push_str("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n");
    sse
}

async fn anthropic_messages(
    State(state): State<MockUpstreamState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.record("/v1/messages", &headers, &body);
    let model = body["model"].as_str().unwrap_or("claude-up").to_owned();
    let tool = wants_tool(&body);
    if body["stream"].as_bool().unwrap_or(false) {
        return sse_response(anthropic_sse(&model, tool));
    }
    let (content, stop_reason) = if tool {
        (
            json!([{
                "type": "tool_use", "id": "toolu_up1", "name": "get_weather",
                "input": {"city": "Lyon"}
            }]),
            "tool_use",
        )
    } else {
        (
            json!([{"type": "text", "text": "hi from claude"}]),
            "end_turn",
        )
    };
    Json(json!({
        "id": "msg_up1", "type": "message", "role": "assistant", "model": model,
        "content": content, "stop_reason": stop_reason, "stop_sequence": null,
        "usage": {"input_tokens": 12, "output_tokens": 6}
    }))
    .into_response()
}

async fn anthropic_count_tokens(
    State(state): State<MockUpstreamState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.record("/v1/messages/count_tokens", &headers, &body);
    Json(json!({"input_tokens": 77})).into_response()
}

async fn openai_embeddings(
    State(state): State<MockUpstreamState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.record("/v1/embeddings", &headers, &body);
    Json(json!({
        "object": "list",
        "model": body["model"],
        "data": [{"object": "embedding", "index": 0, "embedding": [0.25, 0.5, 0.75]}],
        "usage": {"prompt_tokens": 3, "total_tokens": 3}
    }))
    .into_response()
}

async fn openai_completions(
    State(state): State<MockUpstreamState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.record("/v1/completions", &headers, &body);
    Json(json!({
        "id": "cmpl-up1", "object": "text_completion", "created": 1700000000u64,
        "model": body["model"],
        "choices": [{"text": "legacy up", "index": 0, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 2, "completion_tokens": 2, "total_tokens": 4}
    }))
    .into_response()
}

fn mock_native_response(id: &str, model: &str) -> Value {
    json!({
        "id": id,
        "object": "response",
        "created_at": 1700000000u64,
        "status": "completed",
        "model": model,
        "output": [{
            "type": "message",
            "id": "msg_up_1",
            "role": "assistant",
            "status": "completed",
            "content": [{"type": "output_text", "text": "native upstream text", "annotations": []}]
        }],
        "parallel_tool_calls": false,
        "tool_choice": "auto",
        "tools": [],
        "usage": {"input_tokens": 5, "output_tokens": 3, "total_tokens": 8}
    })
}

async fn openai_responses(
    State(state): State<MockUpstreamState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.record("/v1/responses", &headers, &body);
    let model = body["model"].as_str().unwrap_or("gpt-r").to_owned();
    if body["stream"] == Value::Bool(true) {
        return sse_response(
            "event: response.created\ndata: {\"type\":\"response.created\"}\n\n\
             event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"native upstream delta\"}\n\n\
             event: response.completed\ndata: {\"type\":\"response.completed\"}\n\n\
             data: [DONE]\n\n"
                .to_owned(),
        );
    }
    let mut reply = mock_native_response("resp_up_native_1", &model);
    reply["reasoning"] = body.get("reasoning").cloned().unwrap_or(Value::Null);
    Json(reply).into_response()
}

async fn responses_retrieve(
    State(state): State<MockUpstreamState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    state.record(&format!("/v1/responses/{id}"), &headers, &json!({}));
    if id == "missing" {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": "not found", "type": "invalid_request_error"}})),
        )
            .into_response();
    }
    Json(mock_native_response(&id, "gpt-r")).into_response()
}

async fn responses_delete(
    State(state): State<MockUpstreamState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    state.record(
        &format!("/v1/responses/{id}"),
        &headers,
        &json!({"method": "DELETE"}),
    );
    if id == "missing" {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(json!({"id": id, "object": "response.deleted", "deleted": true})).into_response()
}

async fn responses_cancel(
    State(state): State<MockUpstreamState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    state.record(&format!("/v1/responses/{id}/cancel"), &headers, &json!({}));
    let mut reply = mock_native_response(&id, "gpt-r");
    reply["status"] = Value::String("cancelled".into());
    Json(reply).into_response()
}

async fn responses_input_items(
    State(state): State<MockUpstreamState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    state.record(
        &format!("/v1/responses/{id}/input_items"),
        &headers,
        &json!({}),
    );
    Json(json!({
        "object": "list",
        "first_id": "msg_up_in_1",
        "last_id": "msg_up_in_1",
        "has_more": false,
        "data": [{
            "id": "msg_up_in_1",
            "type": "message",
            "role": "user",
            "status": "completed",
            "content": [{"type": "input_text", "text": "upstream input item"}]
        }]
    }))
    .into_response()
}

async fn responses_input_tokens(
    State(state): State<MockUpstreamState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.record("/v1/responses/input_tokens", &headers, &body);
    Json(json!({"object": "response.input_tokens", "input_tokens": 37})).into_response()
}

struct UpstreamServers {
    openai_base: String,
    anthropic_base: String,
    state: MockUpstreamState,
}

async fn spawn_mock_upstream() -> UpstreamServers {
    let state = MockUpstreamState::default();
    let router = AxumRouter::new()
        .route("/v1/chat/completions", axum_post(openai_chat))
        .route("/v1/messages", axum_post(anthropic_messages))
        .route(
            "/v1/messages/count_tokens",
            axum_post(anthropic_count_tokens),
        )
        .route("/v1/embeddings", axum_post(openai_embeddings))
        .route("/v1/completions", axum_post(openai_completions))
        .route("/v1/responses", axum_post(openai_responses))
        .route(
            "/v1/responses/{id}",
            axum_get(responses_retrieve).delete(responses_delete),
        )
        .route("/v1/responses/{id}/cancel", axum_post(responses_cancel))
        .route(
            "/v1/responses/{id}/input_items",
            axum_get(responses_input_items),
        )
        .route(
            "/v1/responses/input_tokens",
            axum_post(responses_input_tokens),
        )
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let base = format!("http://{addr}");
    UpstreamServers {
        openai_base: format!("{base}/v1"),
        anthropic_base: base.clone(), // also tests base_url without /v1 suffix
        state,
    }
}

fn provider(name: &str, kind: UpstreamKind, base_url: &str, models: &[&str]) -> UpstreamProvider {
    UpstreamProvider {
        name: name.to_owned(),
        kind,
        base_url: base_url.to_owned(),
        api_key: Some(format!("secret-{name}")),
        models: models.iter().map(|m| (*m).to_owned()).collect(),
        ..UpstreamProvider::default()
    }
}

async fn build_app(upstreams: Vec<UpstreamProvider>) -> axum::Router {
    let dir = temp_dir("upstream-e2e");
    let repo_root = dir.join("repo");
    install_repo_model(&repo_root, LOCAL_MODEL);

    let pairing = Arc::new(PairingManager::load_or_create(&dir, "Test-PC").unwrap());
    let registry = Arc::new(std::sync::Mutex::new(
        DeviceRegistry::load(dir.join("devices.json")).unwrap(),
    ));
    let scheduler = Arc::new(AsyncMutex::new(Scheduler::default()));

    let config = RouterConfig {
        data_dir: dir.clone(),
        repo: RepoConfig {
            path: repo_root.clone(),
            max_size_gb: 1,
            local_dirs: Vec::new(),
        },
        upstreams,
        ..RouterConfig::default()
    };
    let repo = Arc::new(ModelRepository::open(repo_root).unwrap());
    let downloads = DownloadManager::new(repo.clone(), 1).unwrap();
    let kb = Arc::new(bicycle_kb::KbStore::open_in_memory().await.unwrap());
    build_router(AppState {
        config: Arc::new(config),
        repo,
        registry,
        workers: ConnectionManager::new(),
        scheduler,
        pairing,
        api_keys: Arc::new(ApiKeyStore::in_memory()),
        sessions: Arc::new(SessionStore::open_in_memory().await.unwrap()),
        runtimes: Default::default(),
        downloads,
        kb,
    })
}

async fn post(app: &axum::Router, uri: &str, body: Value) -> (StatusCode, String) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .header("authorization", "Bearer test-key")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

fn weather_tools() -> Value {
    json!([{
        "type": "function",
        "function": {
            "name": "get_weather",
            "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
        }
    }])
}

fn responses_weather_tools() -> Value {
    json!([{
        "type": "function",
        "name": "get_weather",
        "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
    }])
}

#[tokio::test]
async fn openai_chat_passthrough_and_model_mapping() {
    let servers = spawn_mock_upstream().await;
    let mut p = provider(
        "openai",
        UpstreamKind::OpenAi,
        &servers.openai_base,
        &["mapped-openai"],
    );
    p.model_map
        .insert("public-alias".into(), "mapped-openai".into());
    let app = build_app(vec![p]).await;

    // Non-stream passthrough strips router-only fields and maps model name.
    let (status, body) = post(
        &app,
        "/v1/chat/completions",
        json!({
            "model": "public-alias",
            "messages": [{"role": "user", "content": "hi"}],
            "session_id": "should-not-leak",
            "top_k": 7
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reply: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        reply["choices"][0]["message"]["content"],
        "hello from openai"
    );

    let sent = servers.state.last("/v1/chat/completions");
    assert_eq!(sent.body["model"], "mapped-openai");
    assert!(sent.body.get("session_id").is_none());
    assert!(sent.body.get("top_k").is_none());
    assert_eq!(
        sent.headers.get("authorization").map(String::as_str),
        Some("Bearer secret-openai")
    );

    // Stream passthrough is raw SSE and ends with [DONE].
    let (status, body) = post(
        &app,
        "/v1/chat/completions",
        json!({
            "model": "mapped-openai",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.trim_end().ends_with("data: [DONE]"), "{body}");
    assert!(body.contains("from openai"), "{body}");
}

#[tokio::test]
async fn openai_chat_crosses_to_anthropic_with_tools_and_streams() {
    let servers = spawn_mock_upstream().await;
    let p = provider(
        "claude",
        UpstreamKind::Anthropic,
        &servers.anthropic_base,
        &["claude-up"],
    );
    let app = build_app(vec![p]).await;

    // Non-stream cross-protocol tool call.
    let (status, body) = post(
        &app,
        "/v1/chat/completions",
        json!({
            "model": "claude-up",
            "messages": [{"role": "user", "content": "use_tool get_weather"}],
            "tools": weather_tools(),
            "max_completion_tokens": 99,
            "top_k": 30
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reply: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(reply["model"], "claude-up");
    assert_eq!(reply["choices"][0]["finish_reason"], "tool_calls");
    let call = &reply["choices"][0]["message"]["tool_calls"][0];
    assert_eq!(call["function"]["name"], "get_weather");
    assert_eq!(
        serde_json::from_str::<Value>(call["function"]["arguments"].as_str().unwrap()).unwrap(),
        json!({"city": "Lyon"})
    );
    let sent = servers.state.last("/v1/messages");
    assert_eq!(sent.body["model"], "claude-up");
    assert_eq!(sent.body["max_tokens"], 99);
    assert!(sent.body.get("top_k").is_none(), "{:?}", sent.body);
    assert_eq!(sent.body["tools"][0]["input_schema"]["type"], "object");
    assert_eq!(
        sent.headers.get("x-api-key").map(String::as_str),
        Some("secret-claude")
    );
    assert_eq!(
        sent.headers.get("anthropic-version").map(String::as_str),
        Some("2023-06-01")
    );

    // Streaming cross-protocol: Anthropic SSE -> OpenAI chunks.
    let (status, body) = post(
        &app,
        "/v1/chat/completions",
        json!({
            "model": "claude-up",
            "messages": [{"role": "user", "content": "use_tool"}],
            "tools": weather_tools(),
            "stream": true,
            "stream_options": {"include_usage": true}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.trim_end().ends_with("data: [DONE]"), "{body}");
    let mut arg_text = String::new();
    let mut saw_tool_name = false;
    let mut saw_finish_tool = false;
    let mut saw_usage = false;
    for line in body.lines() {
        let Some(data) = line.strip_prefix("data: ") else {
            continue;
        };
        if data == "[DONE]" {
            continue;
        }
        let chunk: Value = serde_json::from_str(data).unwrap();
        if let Some(deltas) = chunk["choices"][0]["delta"]["tool_calls"].as_array() {
            if deltas[0]["function"]["name"] == "get_weather" {
                saw_tool_name = true;
            }
            if let Some(args) = deltas[0]["function"]["arguments"].as_str() {
                arg_text.push_str(args);
            }
        }
        if chunk["choices"][0]["finish_reason"] == "tool_calls" {
            saw_finish_tool = true;
        }
        if chunk.get("usage").is_some_and(|u| !u.is_null()) {
            saw_usage = true;
        }
    }
    assert!(saw_tool_name, "{body}");
    assert_eq!(arg_text, "{\"city\":\"Lyon\"}");
    assert!(saw_finish_tool, "{body}");
    assert!(saw_usage, "{body}");
}

#[tokio::test]
async fn anthropic_messages_native_and_cross_to_openai() {
    let servers = spawn_mock_upstream().await;
    let claude = provider(
        "claude",
        UpstreamKind::Anthropic,
        &servers.anthropic_base,
        &["claude-native"],
    );
    let openai = provider(
        "openai",
        UpstreamKind::OpenAi,
        &servers.openai_base,
        &["openai-chat"],
    );
    let app = build_app(vec![claude, openai]).await;

    // Native Anthropic -> Anthropic passthrough, sampling fields preserved.
    let (status, body) = post(
        &app,
        "/v1/messages",
        json!({
            "model": "claude-native",
            "max_tokens": 128,
            "temperature": 0.3,
            "top_k": 20,
            "system": "be brief",
            "messages": [{"role": "user", "content": "hello"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reply: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(reply["type"], "message");
    assert_eq!(reply["content"][0]["text"], "hi from claude");
    let sent = servers.state.last("/v1/messages");
    assert_eq!(sent.body["temperature"], 0.3);
    assert_eq!(sent.body["top_k"], 20);
    assert_eq!(sent.body["system"], "be brief");
    assert_eq!(
        sent.headers.get("x-api-key").map(String::as_str),
        Some("secret-claude")
    );

    // Anthropic -> OpenAI non-stream tool_use with sampling forwarded.
    let anthropic_tools = json!([{
        "name": "get_weather", "description": "Weather",
        "input_schema": {"type": "object"}
    }]);
    let (status, body) = post(
        &app,
        "/v1/messages",
        json!({
            "model": "openai-chat",
            "max_tokens": 200,
            "temperature": 0.25,
            "top_k": 11,
            "tools": anthropic_tools,
            "tool_choice": {"type": "any"},
            "messages": [{"role": "user", "content": "use_tool"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reply: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(reply["type"], "message");
    assert_eq!(reply["stop_reason"], "tool_use");
    assert_eq!(reply["content"][0]["type"], "tool_use");
    assert_eq!(reply["content"][0]["name"], "get_weather");
    assert_eq!(reply["content"][0]["input"], json!({"city": "Paris"}));
    assert_eq!(reply["model"], "openai-chat");
    let sent = servers.state.last("/v1/chat/completions");
    assert_eq!(sent.body["temperature"], 0.25);
    assert_eq!(sent.body["tool_choice"], "required");
    assert_eq!(sent.body["tools"][0]["function"]["name"], "get_weather");

    // Anthropic -> OpenAI streaming tool_calls -> Anthropic tool_use SSE.
    let (status, body) = post(
        &app,
        "/v1/messages",
        json!({
            "model": "openai-chat",
            "max_tokens": 200,
            "messages": [{"role": "user", "content": "use_tool"}],
            "stream": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("event: message_start"), "{body}");
    assert!(body.contains("\"type\":\"tool_use\""), "{body}");
    assert!(body.contains("event: content_block_delta"), "{body}");
    assert!(body.contains("\"partial_json\""), "{body}");
    assert!(body.contains("\"stop_reason\":\"tool_use\""), "{body}");
    assert!(body.contains("event: message_stop"), "{body}");
    assert!(!body.contains("[DONE]"), "{body}");
}

#[tokio::test]
async fn responses_relays_to_openai_and_anthropic_upstreams() {
    let servers = spawn_mock_upstream().await;
    let claude = provider(
        "claude",
        UpstreamKind::Anthropic,
        &servers.anthropic_base,
        &["claude-r"],
    );
    let openai = provider(
        "openai",
        UpstreamKind::OpenAi,
        &servers.openai_base,
        &["gpt-r"],
    );
    let app = build_app(vec![claude, openai]).await;

    // Non-stream Responses go natively to upstream `/v1/responses` (no chat bridge):
    // `reasoning` and `previous_response_id` are forwarded and native output kept.
    let (status, body) = post(
        &app,
        "/v1/responses",
        json!({
            "model": "gpt-r",
            "input": "use_tool",
            "instructions": "be concise",
            "reasoning": {"effort": "high"},
            "previous_response_id": "resp_prev_1",
            "tools": [{"type": "function", "name": "get_weather", "parameters": {"type": "object"}}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reply: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(reply["object"], "response");
    assert_eq!(reply["id"], "resp_up_native_1");
    assert_eq!(
        reply["output"][0]["content"][0]["text"],
        "native upstream text"
    );
    assert_eq!(reply["reasoning"]["effort"], "high");
    let sent = servers.state.last("/v1/responses");
    assert_eq!(sent.body["model"], "gpt-r");
    assert_eq!(sent.body["stream"], false);
    assert_eq!(sent.body["reasoning"]["effort"], "high");
    assert_eq!(sent.body["previous_response_id"], "resp_prev_1");
    assert_eq!(
        sent.headers.get("authorization").map(String::as_str),
        Some("Bearer secret-openai")
    );

    // Stream Responses are raw-passed-through from native upstream `/responses`.
    let (status, body) = post(
        &app,
        "/v1/responses",
        json!({
            "model": "gpt-r",
            "input": "stream please",
            "stream": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("native upstream delta"), "{body}");
    assert!(body.contains("event: response.completed"), "{body}");
    assert!(body.trim_end().ends_with("data: [DONE]"), "{body}");
    assert_eq!(
        servers.state.last("/v1/responses").body["stream"],
        Value::Bool(true)
    );
    assert!(
        !servers
            .state
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.path == "/v1/chat/completions" && r.body["model"] == "gpt-r")
    );

    // Sub-resources for native upstream responses route to the OpenAI upstream.
    let send = |method: &str, uri: &str, body: Value| {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", "Bearer test-key")
            .header("content-type", "application/json");
        if body.is_null() {
            builder = builder.header("content-length", "0");
        }
        let bytes = if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        };
        let req = builder.body(bytes).unwrap();
        app.clone().oneshot(req)
    };
    let resp = send("GET", "/v1/responses/resp_up_123", Value::Null)
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["id"],
        "resp_up_123"
    );

    let resp = send("POST", "/v1/responses/resp_up_123/cancel", json!({}))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["status"],
        "cancelled"
    );

    let resp = send("GET", "/v1/responses/resp_up_123/input_items", Value::Null)
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["data"][0]["id"],
        "msg_up_in_1"
    );

    let resp = send(
        "POST",
        "/v1/responses/input_tokens",
        json!({"model": "gpt-r", "input": "count me"}),
    )
    .await
    .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["input_tokens"],
        37
    );
    assert_eq!(
        servers.state.last("/v1/responses/input_tokens").body["model"],
        "gpt-r"
    );

    let resp = send("DELETE", "/v1/responses/resp_up_123", Value::Null)
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["deleted"],
        true
    );

    let resp = send("GET", "/v1/responses/missing", Value::Null)
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Responses -> Anthropic upstream (bridged via chat -> Anthropic messages).
    let (status, body) = post(
        &app,
        "/v1/responses",
        json!({ "model": "claude-r", "input": "hi there" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reply: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(reply["object"], "response");
    assert_eq!(reply["output"][0]["content"][0]["text"], "hi from claude");
    // Anthropic upstream has no `/responses/{id}`: non-stream result is cached
    // locally so official retrieve/delete SDK calls still work.
    let local_id = reply["id"].as_str().unwrap().to_owned();
    let resp = send("GET", &format!("/v1/responses/{local_id}"), Value::Null)
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    // input_items and context are cached locally too (served from local store).
    let resp = send(
        "GET",
        &format!("/v1/responses/{local_id}/input_items"),
        Value::Null,
    )
    .await
    .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(
        !serde_json::from_slice::<Value>(&bytes).unwrap()["data"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // Bridged Anthropic SSE stream is also cached locally on completion.
    let (status, sbody) = post(
        &app,
        "/v1/responses",
        json!({ "model": "claude-r", "input": "stream hi", "stream": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{sbody}");
    assert!(sbody.contains("event: response.completed"), "{sbody}");
    let mut stream_id = None;
    for line in sbody.lines() {
        if let Some(data) = line.strip_prefix("data:") {
            let Ok(val) = serde_json::from_str::<Value>(data.trim()) else {
                continue;
            };
            if val.get("type").and_then(Value::as_str) == Some("response.completed") {
                stream_id = val
                    .get("response")
                    .and_then(|r| r.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
        }
    }
    let stream_id = stream_id.expect("completed stream response id in {sbody}");
    let resp = send("GET", &format!("/v1/responses/{stream_id}"), Value::Null)
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let cached_stream: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(cached_stream["status"], "completed");
    assert!(
        cached_stream["output"][0]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("claude"),
        "{cached_stream}"
    );
    let resp = send(
        "GET",
        &format!("/v1/responses/{stream_id}/input_items"),
        Value::Null,
    )
    .await
    .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = send("DELETE", &format!("/v1/responses/{local_id}"), Value::Null)
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn local_fallback_unknown_models_models_list_and_count_tokens() {
    let servers = spawn_mock_upstream().await;
    let mut upstreams = vec![
        provider(
            "openai",
            UpstreamKind::OpenAi,
            &servers.openai_base,
            &["up-embed"],
        ),
        provider(
            "claude",
            UpstreamKind::Anthropic,
            &servers.anthropic_base,
            &["claude-tok"],
        ),
    ];
    // Also list `local-only-model` in an upstream with prefer = false: local repo
    // has it, local dispatch has no worker, so it falls back to upstream.
    upstreams[0].models.push(LOCAL_MODEL.to_owned());
    let app = build_app(upstreams).await;

    // Models list includes upstream models and get_model finds them.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/models")
                .header("authorization", "Bearer test-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let list: Value = serde_json::from_slice(&bytes).unwrap();
    let ids: Vec<&str> = list["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(ids.contains(&"up-embed"), "{ids:?}");
    assert!(ids.contains(&"claude-tok"), "{ids:?}");

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/models/claude-tok")
                .header("authorization", "Bearer test-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // Local model in repo without a live worker falls back to upstream.
    let (status, body) = post(
        &app,
        "/v1/chat/completions",
        json!({
            "model": LOCAL_MODEL,
            "messages": [{"role": "user", "content": "fallback please"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reply: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        reply["choices"][0]["message"]["content"],
        "hello from openai"
    );

    // Embeddings via OpenAI upstream.
    let (status, body) = post(
        &app,
        "/v1/embeddings",
        json!({"model": "up-embed", "input": "embed me"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reply: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(reply["data"][0]["embedding"], json!([0.25, 0.5, 0.75]));

    // Legacy completions via OpenAI upstream.
    let (status, body) = post(
        &app,
        "/v1/completions",
        json!({"model": "up-embed", "prompt": "hello"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reply: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(reply["choices"][0]["text"], "legacy up");

    // count_tokens: local heuristic for repo model.
    let (status, body) = post(
        &app,
        "/v1/messages/count_tokens",
        json!({
            "model": LOCAL_MODEL,
            "messages": [{"role": "user", "content": "hello world"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reply: Value = serde_json::from_str(&body).unwrap();
    assert!(reply["input_tokens"].as_i64().unwrap() >= 2, "{body}");

    // count_tokens: relay to Anthropic upstream with mapped model.
    let (status, body) = post(
        &app,
        "/v1/messages/count_tokens",
        json!({
            "model": "claude-tok",
            "messages": [{"role": "user", "content": "hello world"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reply: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(reply["input_tokens"], 77);
    let sent = servers.state.last("/v1/messages/count_tokens");
    assert_eq!(sent.body["model"], "claude-tok");
    assert_eq!(
        sent.headers.get("x-api-key").map(String::as_str),
        Some("secret-claude")
    );

    // Unknown model and malformed body return Anthropic error envelopes.
    let (status, body) = post(
        &app,
        "/v1/messages",
        json!({"model": "ghost", "max_tokens": 10, "messages": [{"role": "user", "content": "x"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let reply: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(reply["type"], "error");
    assert_eq!(reply["error"]["type"], "not_found_error");

    let (status, body) = post(&app, "/v1/messages", json!({"model": "claude-tok"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let reply: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(reply["type"], "error");
    assert_eq!(reply["error"]["type"], "invalid_request_error");
}
#[tokio::test]
async fn mid_stream_disconnect_does_not_fake_completion() {
    use tokio::io::AsyncWriteExt as _;

    // Raw HTTP/1.1 server that writes headers + one chunked SSE frame, then drops TCP.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let chunk = "data: {\"id\":\"chatcmpl-cut\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n".to_string();
                let payload = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n{:x}\r\n{}\r\n",
                    chunk.len(),
                    chunk
                );
                let _ = socket.write_all(payload.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    let mut up = provider(
        "oai",
        UpstreamKind::OpenAi,
        &format!("http://{addr}/v1"),
        &["cut-stream"],
    );
    up.model_map
        .insert("cut-stream".into(), "cut-stream-up".into());
    let app = build_app(vec![up]).await;

    // Cross-protocol OpenAI chat SSE -> Anthropic Messages SSE.
    let (status, body) = post(
        &app,
        "/v1/messages",
        json!({
            "model": "cut-stream", "max_tokens": 16, "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("event: error"), "{body}");
    assert!(!body.contains("message_stop"), "{body}");
    assert!(!body.contains("\"stop_reason\":\"end_turn\""), "{body}");

    // Native OpenAI `/responses` passthrough aborts the downstream body rather
    // than fabricating `response.completed`.
    // Anthropic SSE -> Responses SSE (bridged): mid-flight disconnect surfaces
    // as `response.failed` and never `response.completed`.
    let anth_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let anth_addr = anth_listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = anth_listener.accept().await {
            tokio::spawn(async move {
                let chunk = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\n".to_string();
                let payload = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n{:x}\r\n{}\r\n",
                    chunk.len(),
                    chunk
                );
                let _ = socket.write_all(payload.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    let anth_up = provider(
        "anth-cut",
        UpstreamKind::Anthropic,
        &format!("http://{anth_addr}"),
        &["cut-anth"],
    );
    let app_anth = build_app(vec![anth_up]).await;
    let (status, body) = post(
        &app_anth,
        "/v1/responses",
        json!({
            "model": "cut-anth", "input": "hi", "stream": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("response.failed"), "{body}");
    assert!(!body.contains("response.completed"), "{body}");
}

#[tokio::test]
async fn beta_headers_forwarded_and_top_k_stripped_and_tool_history_native() {
    let servers = spawn_mock_upstream().await;
    let anth = provider(
        "anth",
        UpstreamKind::Anthropic,
        &servers.anthropic_base,
        &["claude-up"],
    );
    let oai = provider(
        "oai",
        UpstreamKind::OpenAi,
        &servers.openai_base,
        &["gpt-up"],
    );
    let app = build_app(vec![anth, oai]).await;

    // Anthropic passthrough forwards anthropic-beta and anthropic-version.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .header("anthropic-beta", "context-1m-2025-08-07")
                .header("anthropic-version", "2023-06-01")
                .body(Body::from(
                    json!({
                        "model": "claude-up", "max_tokens": 16,
                        "messages": [{"role": "user", "content": "hi"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let recorded = servers.state.last("/v1/messages");
    assert_eq!(
        recorded.headers.get("anthropic-beta").map(String::as_str),
        Some("context-1m-2025-08-07"),
        "{:?}",
        recorded.headers
    );

    // count_tokens also forwards anthropic-beta.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages/count_tokens")
                .header("content-type", "application/json")
                .header("anthropic-beta", "tools-2024-04-04")
                .body(Body::from(
                    json!({
                        "model": "claude-up",
                        "messages": [{"role": "user", "content": "count me"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let recorded = servers.state.last("/v1/messages/count_tokens");
    assert_eq!(
        recorded.headers.get("anthropic-beta").map(String::as_str),
        Some("tools-2024-04-04")
    );

    // Anthropic -> OpenAI bridge strips top_k (OpenAI 400 otherwise).
    let (status, body) = post(
        &app,
        "/v1/messages",
        json!({
            "model": "gpt-up", "max_tokens": 32, "top_k": 5,
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let recorded = servers.state.last("/v1/chat/completions");
    assert!(recorded.body.get("top_k").is_none(), "{:?}", recorded.body);
    assert_eq!(recorded.body["max_tokens"], json!(32));

    // Responses tool history reaches chat upstream as native tool_calls + tool messages.
    let (status, _) = post(
        &app,
        "/v1/responses",
        json!({
            "model": "gpt-up",
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "weather?"}]},
                {"type": "function_call", "name": "get_weather", "arguments": "{\"city\":\"Paris\"}", "call_id": "c1"},
                {"type": "function_call_output", "call_id": "c1", "output": "sunny"}
            ],
            "tools": responses_weather_tools()
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // OpenAI upstream: native `/v1/responses` items forwarded without chat rewrite.
    let recorded = servers.state.last("/v1/responses");
    let input = recorded.body["input"].as_array().unwrap();
    assert_eq!(input[1]["type"], json!("function_call"), "{input:#?}");
    assert_eq!(input[1]["call_id"], json!("c1"));
    assert_eq!(input[2]["type"], json!("function_call_output"));
    assert_eq!(input[2]["call_id"], json!("c1"));
    assert_eq!(input[2]["output"], json!("sunny"));
}

#[tokio::test]
async fn sdk_typed_fields_forward_and_reject_non_sdk_shapes() {
    let servers = spawn_mock_upstream().await;
    let openai = provider(
        "openai",
        UpstreamKind::OpenAi,
        &servers.openai_base,
        &["gpt-up"],
    );
    let app = build_app(vec![openai]).await;

    // Typed SDK fields round-trip verbatim to an OpenAI upstream.
    let format = json!({
        "type": "json_schema",
        "json_schema": { "name": "answer", "schema": {"type": "object"}, "strict": true }
    });
    let (status, body) = post(
        &app,
        "/v1/chat/completions",
        json!({
            "model": "gpt-up",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": weather_tools(),
            "tool_choice": "auto",
            "response_format": format,
            "prompt_cache_key": "cache-1"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sent = servers.state.last("/v1/chat/completions");
    assert_eq!(sent.body["tools"], weather_tools());
    assert_eq!(sent.body["tool_choice"], json!("auto"));
    assert_eq!(sent.body["response_format"], format);
    assert_eq!(sent.body["prompt_cache_key"], json!("cache-1"));

    // Non-SDK tool_choice / malformed tools fail in the extractor, never forwarded.
    let before = servers.state.requests.lock().unwrap().len();
    let (status, body) = post(
        &app,
        "/v1/chat/completions",
        json!({
            "model": "gpt-up",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": weather_tools(),
            "tool_choice": {"type": "not_a_tool_choice"}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let err_body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(err_body["error"]["type"], "invalid_request_error");

    // Non-boolean stream on /v1/messages returns Anthropic error envelope.
    let (status, body) = post(
        &app,
        "/v1/messages",
        json!({
            "model": "gpt-up",
            "max_tokens": 16,
            "stream": "yes",
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let err_body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(err_body["type"], "error");
    assert_eq!(err_body["error"]["type"], "invalid_request_error");
    assert_eq!(
        servers.state.requests.lock().unwrap().len(),
        before,
        "invalid bodies must not reach upstream"
    );
}

#[tokio::test]
async fn wildcard_upstream_does_not_claim_unknown_get_model() {
    let servers = spawn_mock_upstream().await;
    let up = provider("wild", UpstreamKind::OpenAi, &servers.openai_base, &["*"]);
    let app = build_app(vec![up]).await;

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/models/definitely-unknown-model")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // Listing still omits the literal "*" pseudo-model.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/models")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    let ids: Vec<&str> = v["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(!ids.contains(&"*"), "{ids:?}");
}
