//! KB gold-standard eval runner.
//!
//! Runs `evals/kb/dataset.json` through the real router HTTP surface: ingest
//! the corpus, retrieve per question, answer with citations, and score the
//! model's tool choices. Without `--base-url` it boots the same loopback
//! worker fixture as `kb_e2e` with a `MockEngine` (a plumbing smoke test and a
//! retrieval baseline); `--base-url` points it at a running router with real
//! models.
//!
//! ```sh
//! cargo test -p bicycle-router --test kb_eval -- --gate
//! cargo test -p bicycle-router --test kb_eval -- \
//!   --base-url http://127.0.0.1:8443 --control-token "$TOKEN" --api-key "$KEY" \
//!   --chat-model qwen2.5-7b-instruct-q4_k_m --embedding-model bge-small-zh \
//!   --label baseline --gate
//! ```

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use bicycle_protocol::manifest::{ModelManifest, ModelSource, SourceKind};
use bicycle_router::{
    config::{RepoConfig, RouterConfig, RoutingConfig},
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
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tokio_stream::wrappers::TcpListenerStream;

const MODEL: &str = "mock-model";

// ============================================================================
// Loopback fixture (same shape as `kb_e2e`, served over TCP for the runner)
// ============================================================================

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-kb-eval-{name}-{}-{nanos}",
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

fn install_repo_model(repo_root: &Path) {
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
    base_url: String,
    control_token: String,
    dir: PathBuf,
    worker: tokio::task::JoinHandle<Result<(), bicycle_worker_core::session::SessionError>>,
}

impl Fixture {
    fn cleanup(self) {
        self.worker.abort();
        std::fs::remove_dir_all(self.dir).ok();
    }
}

/// Router + one loopback worker running a `MockEngine`, served over TCP.
async fn mock_fixture(name: &str) -> Fixture {
    let dir = temp_dir(name);
    let repo_root = dir.join("repo");
    install_repo_model(&repo_root);

    let pairing = Arc::new(PairingManager::load_or_create(&dir, "Test-PC").unwrap());
    let control_token = pairing.identity().token.clone();
    let pairing_secret = pairing.pairing_secret().0;
    let registry = Arc::new(std::sync::Mutex::new(
        DeviceRegistry::load(dir.join("devices.json")).unwrap(),
    ));
    let scheduler = Arc::new(AsyncMutex::new(Scheduler::default()));
    let link = WorkerLink::new(pairing.clone(), registry.clone(), scheduler.clone());
    let connections: ConnectionManager = link.connections.clone();

    let grpc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let grpc_addr = grpc_listener.local_addr().unwrap();
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(link.into_server())
            .serve_with_incoming(TcpListenerStream::new(grpc_listener))
            .await
            .unwrap();
    });

    let mut session_config =
        SessionConfig::new(format!("http://{grpc_addr}"), "phone-1", "", "Pixel");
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
        // `--route` sends `"model": "auto"`; with no rules every intent falls
        // back to the mock model, so the routed run still exercises the policy.
        routing: RoutingConfig {
            enabled: true,
            default_model: MODEL.into(),
            ..RoutingConfig::default()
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

    let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(http_listener, app).await.unwrap();
    });

    Fixture {
        base_url: format!("http://{http_addr}"),
        control_token,
        dir,
        worker,
    }
}

// ============================================================================
// HTTP client
// ============================================================================

struct Api {
    base: String,
    http: reqwest::Client,
    control_token: String,
    api_key: String,
}

impl Api {
    fn new(base: String, control_token: String, api_key: String) -> Self {
        Self {
            base: base.trim_end_matches('/').to_owned(),
            http: reqwest::Client::new(),
            control_token,
            api_key,
        }
    }

    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        token: &str,
        body: Option<&Value>,
    ) -> Result<Value, String> {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.base))
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"));
        if let Some(body) = body {
            request = request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(serde_json::to_vec(body).map_err(|err| err.to_string())?);
        }
        let response = request.send().await.map_err(|err| err.to_string())?;
        let status = response.status();
        let text = response.text().await.map_err(|err| err.to_string())?;
        if !status.is_success() {
            return Err(format!("{status}: {}", truncate(&text, 300)));
        }
        Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn control(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, String> {
        self.send(method, path, &self.control_token, body).await
    }

    async fn v1(&self, path: &str, body: &Value) -> Result<Value, String> {
        self.send(reqwest::Method::POST, path, &self.api_key, Some(body))
            .await
    }
}

/// Newest audit row id, used to attribute entries to one eval case.
async fn audit_max_id(api: &Api) -> Result<i64, String> {
    let entries = api
        .control(reqwest::Method::GET, "/control/audit?limit=1", None)
        .await?;
    Ok(entries
        .as_array()
        .and_then(|entries| entries.first())
        .and_then(|entry| entry["id"].as_i64())
        .unwrap_or(0))
}

/// Audit entries newer than `since`, newest first.
async fn audit_since(api: &Api, since: i64) -> Result<Vec<Value>, String> {
    let entries = api
        .control(reqwest::Method::GET, "/control/audit?limit=100", None)
        .await?;
    Ok(entries
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| entry["id"].as_i64().unwrap_or(0) > since)
        .collect())
}

// ============================================================================
// Dataset
// ============================================================================

#[derive(Debug, Deserialize)]
struct Dataset {
    version: u32,
    name: String,
    #[serde(default)]
    top_k: Option<usize>,
    refusal_markers: Vec<String>,
    corpus: Vec<CorpusDoc>,
    #[serde(default)]
    qa: Vec<QaCase>,
    #[serde(default)]
    tool: Vec<ToolCase>,
}

#[derive(Debug, Deserialize)]
struct CorpusDoc {
    id: String,
    name: String,
    path: String,
}

#[derive(Debug, Deserialize)]
struct QaCase {
    id: String,
    question: String,
    #[serde(default)]
    gold_document: Option<String>,
    #[serde(default)]
    gold_snippet: Option<String>,
    /// Synonym groups: every group needs at least one matching term.
    #[serde(default)]
    answer_terms: Vec<Vec<String>>,
    #[serde(default)]
    expect_refusal: bool,
}

#[derive(Debug, Deserialize)]
struct ToolCase {
    id: String,
    prompt: String,
    tools: Vec<String>,
    #[serde(default)]
    expected_tool: Option<String>,
    #[serde(default)]
    expected_arguments: BTreeMap<String, String>,
    /// Run tools for real (`auto_execute_tools`) and score the final answer.
    #[serde(default)]
    execute: bool,
    /// Files written into `<data_dir>/workspace` (or `--workspace`) first.
    #[serde(default)]
    workspace: BTreeMap<String, String>,
    /// The audit outcome of the executed tool must contain these terms.
    #[serde(default)]
    expected_tool_result_terms: Vec<Vec<String>>,
    /// The final answer must contain one term of every group.
    #[serde(default)]
    expected_answer_terms: Vec<Vec<String>>,
    /// The tool is expected to fail (missing file, denied permission, …).
    #[serde(default)]
    expect_tool_error: bool,
}

impl Dataset {
    /// Structural checks that catch typos before a single request is sent.
    fn validate(&self, dir: &Path) -> Result<(), String> {
        if self.version != 1 {
            return Err(format!("unsupported dataset version {}", self.version));
        }
        if self.corpus.is_empty() {
            return Err("dataset has no corpus documents".into());
        }
        if self.qa.is_empty() && self.tool.is_empty() {
            return Err("dataset has no cases".into());
        }
        let mut names = std::collections::BTreeSet::new();
        for doc in &self.corpus {
            if !names.insert(doc.name.as_str()) {
                return Err(format!("duplicate corpus name {:?}", doc.name));
            }
            if !dir.join(&doc.path).is_file() {
                return Err(format!("corpus file {:?} does not exist", doc.path));
            }
        }
        for case in &self.qa {
            if case.expect_refusal {
                continue;
            }
            let (Some(document), Some(snippet)) = (&case.gold_document, &case.gold_snippet) else {
                return Err(format!(
                    "case {:?}: gold_document and gold_snippet are required",
                    case.id
                ));
            };
            let doc = self
                .corpus
                .iter()
                .find(|doc| &doc.name == document)
                .ok_or_else(|| format!("case {:?}: unknown gold document {document:?}", case.id))?;
            let content = std::fs::read_to_string(dir.join(&doc.path))
                .map_err(|err| format!("case {:?}: {}: {err}", case.id, doc.path))?;
            if !content.contains(snippet) {
                return Err(format!(
                    "case {:?}: gold snippet {snippet:?} not found in {document:?}",
                    case.id
                ));
            }
        }
        for case in &self.tool {
            for tool in &case.tools {
                tool_spec(tool)?;
            }
            if case.execute && case.expected_tool.is_none() {
                return Err(format!(
                    "case {:?}: execute cases need expected_tool",
                    case.id
                ));
            }
            for path in case.workspace.keys() {
                let relative = Path::new(path);
                if relative.is_absolute()
                    || relative
                        .components()
                        .any(|part| matches!(part, std::path::Component::ParentDir))
                {
                    return Err(format!(
                        "case {:?}: workspace path {path:?} must stay inside the workspace",
                        case.id
                    ));
                }
            }
        }
        Ok(())
    }
}

fn default_dataset_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../evals/kb/dataset.json")
}

// ============================================================================
// Tools
// ============================================================================

/// The built-in tool schemas a dataset case may offer.
fn tool_spec(name: &str) -> Result<Value, String> {
    Ok(match name {
        "read_file" => json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "读取工作区内的一个文件",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "相对工作区根目录的路径" }
                    },
                    "required": ["path"]
                }
            }
        }),
        "write_file" => json!({
            "type": "function",
            "function": {
                "name": "write_file",
                "description": "把内容写入工作区的一个文件",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "相对工作区根目录的路径" },
                        "content": { "type": "string", "description": "文件内容" }
                    },
                    "required": ["path", "content"]
                }
            }
        }),
        "kb_search" => json!({
            "type": "function",
            "function": {
                "name": "kb_search",
                "description": "在知识库集合中检索与问题相关的文档片段",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "collection_id": { "type": "string", "description": "知识库集合 id" },
                        "query": { "type": "string", "description": "检索问题" },
                        "top_k": { "type": "integer", "description": "返回片段数，默认 4" }
                    },
                    "required": ["collection_id", "query"]
                }
            }
        }),
        other => return Err(format!("unknown tool {other:?} in the dataset")),
    })
}

// ============================================================================
// Tool-selection run (SSE, so TTFT is observable)
// ============================================================================

struct ToolRun {
    tool: Option<String>,
    arguments: String,
    content: String,
    /// Model the router actually ran (differs from the request when routed).
    model: Option<String>,
    usage: Option<Value>,
    latency_ms: f64,
    ttft_ms: Option<f64>,
}

impl ToolRun {
    fn tokens_per_sec(&self) -> Option<f64> {
        let usage = self.usage.as_ref()?;
        let completion = usage["completion_tokens"].as_f64()?;
        if completion <= 0.0 {
            return None;
        }
        let seconds = match self.ttft_ms {
            Some(ttft) => (self.latency_ms - ttft) / 1000.0,
            None => self.latency_ms / 1000.0,
        };
        (seconds > 0.0).then(|| completion / seconds)
    }
}

async fn run_tool_prompt(
    api: &Api,
    model: &str,
    prompt: &str,
    tools: &[Value],
) -> Result<ToolRun, String> {
    let body = json!({
        "model": model,
        "messages": [{ "role": "user", "content": prompt }],
        "tools": tools,
        "tool_choice": "auto",
        "temperature": 0,
        "max_tokens": 256,
        "stream": true,
        "stream_options": { "include_usage": true }
    });
    let started = Instant::now();
    let mut response = api
        .http
        .post(format!("{}/v1/chat/completions", api.base))
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", api.api_key),
        )
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&body).map_err(|err| err.to_string())?)
        .send()
        .await
        .map_err(|err| err.to_string())?;
    if !response.status().is_success() {
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        return Err(format!("{status}: {}", truncate(&text, 300)));
    }

    let mut tool = None;
    let mut arguments = String::new();
    let mut content = String::new();
    let mut model = None;
    let mut usage = None;
    let mut ttft_ms = None;
    let mut buffer = String::new();
    while let Some(chunk) = response.chunk().await.map_err(|err| err.to_string())? {
        buffer.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(newline) = buffer.find('\n') {
            let line: String = buffer.drain(..=newline).collect();
            let line = line.trim();
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(data) else {
                continue;
            };
            if let Some(name) = value["model"].as_str()
                && model.is_none()
            {
                model = Some(name.to_owned());
            }
            if value.get("usage").is_some_and(Value::is_object) {
                usage = value.get("usage").cloned();
            }
            let Some(delta) = value["choices"].get(0).map(|choice| &choice["delta"]) else {
                continue;
            };
            let has_payload = delta
                .get("content")
                .is_some_and(|content| !content.is_null())
                || delta
                    .get("tool_calls")
                    .is_some_and(|calls| !calls.is_null());
            if has_payload && ttft_ms.is_none() {
                ttft_ms = Some(elapsed_ms(started));
            }
            if let Some(text) = delta["content"].as_str() {
                content.push_str(text);
            }
            if let Some(calls) = delta["tool_calls"].as_array() {
                for call in calls {
                    if let Some(name) = call["function"]["name"].as_str()
                        && !name.is_empty()
                    {
                        tool = Some(name.to_owned());
                    }
                    if let Some(args) = call["function"]["arguments"].as_str() {
                        arguments.push_str(args);
                    }
                }
            }
        }
    }
    Ok(ToolRun {
        tool,
        arguments,
        content,
        model,
        usage,
        latency_ms: elapsed_ms(started),
        ttft_ms,
    })
}

// ============================================================================
// Metrics and report
// ============================================================================

#[derive(Debug, Default, Clone, Copy, Serialize)]
struct Metric {
    passed: u32,
    total: u32,
}

impl Metric {
    fn record(&mut self, ok: bool) {
        self.add(u32::from(ok), 1);
    }

    fn add(&mut self, passed: u32, total: u32) {
        self.passed += passed;
        self.total += total;
    }

    fn value(&self) -> Option<f64> {
        (self.total > 0).then(|| self.passed as f64 / self.total as f64)
    }
}

#[derive(Debug, Serialize)]
struct LatencyStats {
    n: usize,
    p50_ms: f64,
    p95_ms: f64,
}

#[derive(Debug, Default, Serialize)]
struct TokenTotals {
    prompt: u64,
    completion: u64,
}

#[derive(Debug, Serialize)]
struct CaseResult {
    id: String,
    kind: &'static str,
    checks: BTreeMap<String, bool>,
    detail: Vec<String>,
    latency_ms: f64,
    /// Model that actually ran the case (routed runs differ per case).
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    /// Why the case could not run; its checks are excluded from the metrics.
    #[serde(skip_serializing_if = "Option::is_none")]
    skipped: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ttft_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tokens_per_sec: Option<f64>,
}

#[derive(Debug, Serialize)]
struct Report {
    dataset: String,
    mode: String,
    label: String,
    /// True when requests went through the routing policy (`"model": "auto"`).
    routed: bool,
    started_at_unix: u64,
    top_k: usize,
    models: BTreeMap<String, String>,
    /// Requests per model that actually ran; the cost/comparison input.
    models_used: BTreeMap<String, u32>,
    tokens: TokenTotals,
    metrics: BTreeMap<String, Metric>,
    latency: BTreeMap<String, LatencyStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ttft: Option<LatencyStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tokens_per_sec: Option<f64>,
    cases: Vec<CaseResult>,
}

fn elapsed_ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn latency_stats(samples: &mut [f64]) -> Option<LatencyStats> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let percentile = |p: f64| {
        let index = ((samples.len() - 1) as f64 * p).round() as usize;
        samples[index]
    };
    Some(LatencyStats {
        n: samples.len(),
        p50_ms: percentile(0.5),
        p95_ms: percentile(0.95),
    })
}

fn mean(samples: &[f64]) -> Option<f64> {
    (!samples.is_empty()).then(|| samples.iter().sum::<f64>() / samples.len() as f64)
}

/// Lowercase and drop whitespace, so `15 天` matches `15天`.
fn normalize(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

fn contains_norm(haystack: &str, needle: &str) -> bool {
    let needle = normalize(needle);
    !needle.is_empty() && normalize(haystack).contains(&needle)
}

fn is_refusal(answer: &str, markers: &[String]) -> bool {
    let answer = normalize(answer);
    markers
        .iter()
        .any(|marker| !marker.is_empty() && answer.contains(&normalize(marker)))
}

/// `[n]` markers in an answer, same contract as the router's citation selector.
fn cited_indexes(answer: &str) -> std::collections::BTreeSet<usize> {
    let bytes = answer.as_bytes();
    let mut indexes = std::collections::BTreeSet::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            let mut j = i + 1;
            let mut number = 0usize;
            let mut digits = 0;
            while j < bytes.len() && bytes[j].is_ascii_digit() && digits < 4 {
                number = number * 10 + (bytes[j] - b'0') as usize;
                j += 1;
                digits += 1;
            }
            if digits > 0 && j < bytes.len() && bytes[j] == b']' {
                indexes.insert(number);
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    indexes
}

fn truncate(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out.replace('\n', " ")
}

// ============================================================================
// Runner
// ============================================================================

#[derive(Default)]
struct Args {
    base_url: Option<String>,
    control_token: Option<String>,
    api_key: Option<String>,
    chat_model: Option<String>,
    embedding_model: Option<String>,
    dataset: Option<PathBuf>,
    /// Directory that receives `execute` cases' workspace files in live mode.
    workspace: Option<PathBuf>,
    top_k: Option<usize>,
    out: Option<PathBuf>,
    label: Option<String>,
    /// Send `"model": "auto"` and let the routing policy pick the model.
    route: bool,
    gate: bool,
    keep: bool,
    min_recall: Option<f64>,
    min_answer: Option<f64>,
    min_citation: Option<f64>,
    min_refusal: Option<f64>,
    min_tool: Option<f64>,
}

fn next_value(iter: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    iter.next().ok_or_else(|| format!("{flag} needs a value"))
}

fn parse_number(flag: &str, value: String) -> Result<f64, String> {
    value.parse().map_err(|err| format!("{flag}: {err}"))
}

impl Args {
    fn parse() -> Result<Self, String> {
        let mut args = Self::default();
        let mut iter = std::env::args().skip(1);
        while let Some(flag) = iter.next() {
            match flag.as_str() {
                "--base-url" => args.base_url = Some(next_value(&mut iter, &flag)?),
                "--control-token" => args.control_token = Some(next_value(&mut iter, &flag)?),
                "--api-key" => args.api_key = Some(next_value(&mut iter, &flag)?),
                "--chat-model" => args.chat_model = Some(next_value(&mut iter, &flag)?),
                "--embedding-model" => args.embedding_model = Some(next_value(&mut iter, &flag)?),
                "--dataset" => args.dataset = Some(PathBuf::from(next_value(&mut iter, &flag)?)),
                "--workspace" => {
                    args.workspace = Some(PathBuf::from(next_value(&mut iter, &flag)?))
                }
                "--out" => args.out = Some(PathBuf::from(next_value(&mut iter, &flag)?)),
                "--label" => args.label = Some(next_value(&mut iter, &flag)?),
                "--top-k" => {
                    args.top_k = Some(
                        next_value(&mut iter, &flag)?
                            .parse()
                            .map_err(|err| format!("{flag}: {err}"))?,
                    )
                }
                "--min-recall" => {
                    args.min_recall = Some(parse_number(&flag, next_value(&mut iter, &flag)?)?)
                }
                "--min-answer" => {
                    args.min_answer = Some(parse_number(&flag, next_value(&mut iter, &flag)?)?)
                }
                "--min-citation" => {
                    args.min_citation = Some(parse_number(&flag, next_value(&mut iter, &flag)?)?)
                }
                "--min-refusal" => {
                    args.min_refusal = Some(parse_number(&flag, next_value(&mut iter, &flag)?)?)
                }
                "--min-tool" => {
                    args.min_tool = Some(parse_number(&flag, next_value(&mut iter, &flag)?)?)
                }
                "--route" => args.route = true,
                "--gate" => args.gate = true,
                "--keep" => args.keep = true,
                other => return Err(format!("unknown argument {other:?}")),
            }
        }
        Ok(args)
    }
}

fn default_out_path(mode: &str, label: &str, routed: bool) -> PathBuf {
    let workspace = std::fs::canonicalize(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .unwrap_or_else(|_| Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace.join("target"));
    let mut suffix = String::new();
    if routed {
        suffix.push_str("-routed");
    }
    if !label.is_empty() {
        suffix.push_str(&format!("-{label}"));
    }
    target
        .join("kb-eval")
        .join(format!("report-{mode}{suffix}.json"))
}

async fn run(args: Args) -> Result<(), String> {
    let started_at_unix = now_unix();
    let dataset_path = args.dataset.clone().unwrap_or_else(default_dataset_path);
    let dataset_dir = dataset_path
        .parent()
        .ok_or("dataset path has no parent")?
        .to_path_buf();
    let text = std::fs::read_to_string(&dataset_path)
        .map_err(|err| format!("{}: {err}", dataset_path.display()))?;
    let dataset: Dataset = serde_json::from_str(&text)
        .map_err(|err| format!("cannot parse {}: {err}", dataset_path.display()))?;
    dataset.validate(&dataset_dir)?;

    let is_live = args.base_url.is_some();
    let mode = if is_live { "live" } else { "mock" };
    if is_live && (args.chat_model.is_none() || args.embedding_model.is_none()) {
        return Err("--chat-model and --embedding-model are required with --base-url".into());
    }
    let chat_model = args.chat_model.clone().unwrap_or_else(|| MODEL.to_owned());
    let embedding_model = args
        .embedding_model
        .clone()
        .unwrap_or_else(|| MODEL.to_owned());
    let top_k = args.top_k.or(dataset.top_k).unwrap_or(4).clamp(1, 12);

    let (api, fixture) = match &args.base_url {
        Some(base) => (
            Api::new(
                base.clone(),
                args.control_token
                    .clone()
                    .ok_or("--control-token is required with --base-url")?,
                args.api_key.clone().unwrap_or_default(),
            ),
            None,
        ),
        None => {
            let fixture = mock_fixture("kb-eval").await;
            let api = Api::new(
                fixture.base_url.clone(),
                fixture.control_token.clone(),
                "test-key".to_owned(),
            );
            (api, Some(fixture))
        }
    };

    // Ingest the corpus into a fresh collection.
    let collection = api
        .control(
            reqwest::Method::POST,
            "/control/kb/collections",
            Some(&json!({
                "name": format!("eval-{}-{}", dataset.name, now_unix()),
                "embedding_model": &embedding_model,
            })),
        )
        .await?;
    let collection_id = collection["id"]
        .as_str()
        .ok_or("the router returned no collection id")?
        .to_owned();

    let mut ingest_errors = Vec::new();
    for doc in &dataset.corpus {
        let content = std::fs::read_to_string(dataset_dir.join(&doc.path))
            .map_err(|err| format!("{}: {err}", doc.path))?;
        if let Err(err) = api
            .control(
                reqwest::Method::POST,
                &format!("/control/kb/collections/{collection_id}/documents"),
                Some(&json!({ "name": &doc.name, "content": content })),
            )
            .await
        {
            ingest_errors.push(format!("{}: {err}", doc.id));
        }
    }
    if !ingest_errors.is_empty() {
        let _ = api
            .control(
                reqwest::Method::DELETE,
                &format!("/control/kb/collections/{collection_id}"),
                None,
            )
            .await;
        if let Some(fixture) = fixture {
            fixture.cleanup();
        }
        return Err(format!("ingest failed: {}", ingest_errors.join("; ")));
    }

    let mut metrics: BTreeMap<String, Metric> = BTreeMap::new();
    let mut cases = Vec::new();
    let mut search_latency = Vec::new();
    let mut query_latency = Vec::new();
    let mut tool_latency = Vec::new();
    let mut tool_execute_latency = Vec::new();
    let mut ttft_samples = Vec::new();
    let mut tok_per_s_samples = Vec::new();
    let mut models_used: BTreeMap<String, u32> = BTreeMap::new();
    let mut token_totals = TokenTotals::default();
    // `--route` replaces the requested model with the `auto` sentinel; the
    // response tells which model the policy picked.
    let request_model = if args.route {
        "auto"
    } else {
        chat_model.as_str()
    };

    // ---- QA, refusal and retrieval cases -----------------------------------
    for case in &dataset.qa {
        let mut checks = BTreeMap::new();
        let mut detail = Vec::new();

        let started = Instant::now();
        let hits = match api
            .control(
                reqwest::Method::POST,
                &format!("/control/kb/collections/{collection_id}/search"),
                Some(&json!({ "query": case.question, "top_k": top_k })),
            )
            .await
        {
            Ok(value) => {
                search_latency.push(elapsed_ms(started));
                value["hits"].as_array().cloned().unwrap_or_default()
            }
            Err(err) => {
                detail.push(format!("search: {err}"));
                Vec::new()
            }
        };
        if let (Some(gold_document), Some(gold_snippet)) = (&case.gold_document, &case.gold_snippet)
        {
            let rank = hits.iter().position(|hit| {
                hit["document_name"].as_str() == Some(gold_document)
                    && hit["text"]
                        .as_str()
                        .is_some_and(|text| contains_norm(text, gold_snippet))
            });
            let found = rank.is_some();
            checks.insert("recall_at_k".into(), found);
            metrics
                .entry("recall_at_k".into())
                .or_default()
                .record(found);
            metrics
                .entry("recall_at_1".into())
                .or_default()
                .record(rank == Some(0));
            if !found {
                detail.push(format!(
                    "gold not in top-{top_k}: {gold_document} · {gold_snippet}"
                ));
            }
        }

        let started = Instant::now();
        let response = match api
            .v1(
                "/v1/kb/query",
                &json!({
                    "model": request_model,
                    "collection_id": &collection_id,
                    "query": case.question,
                    "top_k": top_k,
                    "max_tokens": 256,
                    "temperature": 0
                }),
            )
            .await
        {
            Ok(value) => {
                query_latency.push(elapsed_ms(started));
                value
            }
            Err(err) => {
                detail.push(format!("query: {err}"));
                Value::Null
            }
        };
        let answer = response["answer"].as_str().unwrap_or("");
        let citations = response["citations"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let response_model = response["model"].as_str().map(str::to_owned);
        if let Some(model) = &response_model {
            *models_used.entry(model.clone()).or_insert(0) += 1;
        }
        if let Some(usage) = response.get("usage").filter(|usage| usage.is_object()) {
            token_totals.prompt += usage["prompt_tokens"].as_u64().unwrap_or(0);
            token_totals.completion += usage["completion_tokens"].as_u64().unwrap_or(0);
        }
        let refused = is_refusal(answer, &dataset.refusal_markers);
        let refusal_ok = if case.expect_refusal {
            refused || (answer.trim().is_empty() && citations.is_empty())
        } else {
            !refused
        };
        checks.insert("refusal".into(), refusal_ok);
        metrics
            .entry("refusal_accuracy".into())
            .or_default()
            .record(refusal_ok);
        if !refusal_ok {
            detail.push(format!(
                "refusal: expected {}, answer {:?}",
                case.expect_refusal,
                truncate(answer, 80)
            ));
        }

        let mut case_tokens_per_sec = None;
        if !case.expect_refusal {
            if !case.answer_terms.is_empty() {
                let ok = case
                    .answer_terms
                    .iter()
                    .all(|group| group.iter().any(|term| contains_norm(answer, term)));
                checks.insert("answer_terms".into(), ok);
                metrics.entry("answer_terms".into()).or_default().record(ok);
                if !ok {
                    detail.push(format!(
                        "answer terms {:?} missing in {:?}",
                        case.answer_terms,
                        truncate(answer, 80)
                    ));
                }
            }
            if let (Some(gold_document), Some(gold_snippet)) =
                (&case.gold_document, &case.gold_snippet)
            {
                // Score the markers the answer wrote, not the router's
                // fallback (uncited answers come back with every source).
                let cited = cited_indexes(answer);
                let matching = citations
                    .iter()
                    .filter(|citation| {
                        let index = citation["index"].as_u64().unwrap_or(0) as usize;
                        cited.contains(&index)
                            && citation["document_name"].as_str() == Some(gold_document)
                            && citation["text"]
                                .as_str()
                                .is_some_and(|text| contains_norm(text, gold_snippet))
                    })
                    .count();
                let doc_ok = !cited.is_empty() && matching > 0;
                checks.insert("citation_document".into(), doc_ok);
                metrics
                    .entry("citation_document_accuracy".into())
                    .or_default()
                    .record(doc_ok);
                let entry = metrics.entry("citation_precision".into()).or_default();
                if cited.is_empty() {
                    entry.add(0, 1);
                } else {
                    entry.add(matching as u32, cited.len() as u32);
                }
                if !doc_ok {
                    detail.push(format!(
                        "citation: no match for {gold_document} · {gold_snippet} ({} markers, {} citations)",
                        cited.len(),
                        citations.len()
                    ));
                }
            }
            if let Some(usage) = response.get("usage").filter(|usage| usage.is_object()) {
                let completion = usage["completion_tokens"].as_f64().unwrap_or(0.0);
                let seconds = elapsed_ms(started) / 1000.0;
                if completion > 0.0 && seconds > 0.0 {
                    case_tokens_per_sec = Some(completion / seconds);
                    tok_per_s_samples.push(case_tokens_per_sec.unwrap());
                }
            }
        }

        cases.push(CaseResult {
            id: case.id.clone(),
            kind: "qa",
            checks,
            detail,
            latency_ms: elapsed_ms(started),
            model: response_model,
            skipped: None,
            ttft_ms: None,
            tokens_per_sec: case_tokens_per_sec,
        });
    }

    // ---- Tool selection ----------------------------------------------------
    for case in &dataset.tool {
        if case.execute {
            continue;
        }
        let mut checks = BTreeMap::new();
        let mut detail = Vec::new();
        let tools = case
            .tools
            .iter()
            .map(|name| tool_spec(name))
            .collect::<Result<Vec<_>, _>>()?;
        let run = run_tool_prompt(&api, request_model, &case.prompt, &tools).await;
        let mut latency_ms = 0.0;
        let mut ttft_ms = None;
        let mut tokens_per_sec = None;
        let mut resolved_model = None;
        match run {
            Ok(run) => {
                latency_ms = run.latency_ms;
                ttft_ms = run.ttft_ms;
                tokens_per_sec = run.tokens_per_sec();
                resolved_model = run.model.clone();
                if let Some(model) = &run.model {
                    *models_used.entry(model.clone()).or_insert(0) += 1;
                }
                if let Some(usage) = run.usage.as_ref().filter(|usage| usage.is_object()) {
                    token_totals.prompt += usage["prompt_tokens"].as_u64().unwrap_or(0);
                    token_totals.completion += usage["completion_tokens"].as_u64().unwrap_or(0);
                }
                tool_latency.push(run.latency_ms);
                if let Some(ttft) = run.ttft_ms {
                    ttft_samples.push(ttft);
                }
                if let Some(tps) = tokens_per_sec {
                    tok_per_s_samples.push(tps);
                }
                let selection_ok = match &case.expected_tool {
                    Some(expected) => run.tool.as_deref() == Some(expected.as_str()),
                    None => run.tool.is_none(),
                };
                checks.insert("tool_selection".into(), selection_ok);
                metrics
                    .entry("tool_selection".into())
                    .or_default()
                    .record(selection_ok);
                if !selection_ok {
                    detail.push(format!(
                        "tool: expected {:?}, got {:?} (content {:?})",
                        case.expected_tool,
                        run.tool,
                        truncate(&run.content, 80)
                    ));
                }
                if case.expected_tool.is_some() && !case.expected_arguments.is_empty() {
                    let arguments: Value =
                        serde_json::from_str(&run.arguments).unwrap_or(Value::Null);
                    let ok = case.expected_arguments.iter().all(|(key, expected)| {
                        arguments
                            .get(key)
                            .and_then(Value::as_str)
                            .is_some_and(|actual| actual.contains(expected.as_str()))
                    });
                    checks.insert("tool_arguments".into(), ok);
                    metrics
                        .entry("tool_arguments".into())
                        .or_default()
                        .record(ok);
                    if !ok {
                        detail.push(format!(
                            "arguments: expected {:?}, got {}",
                            case.expected_arguments,
                            truncate(&run.arguments, 120)
                        ));
                    }
                }
            }
            Err(err) => {
                checks.insert("tool_selection".into(), false);
                metrics
                    .entry("tool_selection".into())
                    .or_default()
                    .record(false);
                detail.push(format!("tool call: {err}"));
            }
        }
        cases.push(CaseResult {
            id: case.id.clone(),
            kind: "tool",
            checks,
            detail,
            latency_ms,
            model: resolved_model,
            skipped: None,
            ttft_ms,
            tokens_per_sec,
        });
    }

    // ---- Tool execution: full cascade / agent loop with real results ------
    for case in &dataset.tool {
        if !case.execute {
            continue;
        }
        let mut checks = BTreeMap::new();
        let mut detail = Vec::new();
        let tools = case
            .tools
            .iter()
            .map(|name| tool_spec(name))
            .collect::<Result<Vec<_>, _>>()?;

        // Workspace fixture: the mock router's data dir is known; a live
        // router needs `--workspace <data_dir>/workspace`.
        if !case.workspace.is_empty() {
            let workspace = fixture
                .as_ref()
                .map(|fixture| fixture.dir.join("workspace"))
                .or_else(|| args.workspace.clone());
            let Some(workspace) = workspace else {
                cases.push(CaseResult {
                    id: case.id.clone(),
                    kind: "tool",
                    checks,
                    detail: vec!["no workspace directory: pass --workspace".into()],
                    latency_ms: 0.0,
                    model: None,
                    skipped: Some("no workspace directory (--workspace)".into()),
                    ttft_ms: None,
                    tokens_per_sec: None,
                });
                continue;
            };
            for (path, content) in &case.workspace {
                let target = workspace.join(path);
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|err| format!("{}: {err}", parent.display()))?;
                }
                std::fs::write(&target, content)
                    .map_err(|err| format!("{}: {err}", target.display()))?;
            }
        }

        let since = audit_max_id(&api).await.unwrap_or(0);
        let started = Instant::now();
        let response = api
            .v1(
                "/v1/chat/completions",
                &json!({
                    "model": request_model,
                    "messages": [{ "role": "user", "content": case.prompt }],
                    "tools": tools,
                    "auto_execute_tools": true,
                    "temperature": 0,
                    "max_tokens": 256
                }),
            )
            .await;
        let latency_ms = elapsed_ms(started);
        tool_execute_latency.push(latency_ms);
        let (model, answer) = match response {
            Ok(response) => {
                let model = response["model"].as_str().map(str::to_owned);
                if let Some(model) = &model {
                    *models_used.entry(model.clone()).or_insert(0) += 1;
                }
                if let Some(usage) = response.get("usage").filter(|usage| usage.is_object()) {
                    token_totals.prompt += usage["prompt_tokens"].as_u64().unwrap_or(0);
                    token_totals.completion += usage["completion_tokens"].as_u64().unwrap_or(0);
                }
                (
                    model,
                    response["choices"]
                        .get(0)
                        .map(|choice| {
                            choice["message"]["content"]
                                .as_str()
                                .unwrap_or("")
                                .to_owned()
                        })
                        .unwrap_or_default(),
                )
            }
            Err(err) => {
                detail.push(format!("execute: {err}"));
                (None, String::new())
            }
        };

        let entries = audit_since(&api, since).await.unwrap_or_default();
        let expected_tool = case.expected_tool.as_deref().unwrap_or_default();
        let executed = entries
            .iter()
            .find(|entry| entry["tool"].as_str() == Some(expected_tool));
        let execution_ok = executed
            .is_some_and(|entry| entry["ok"].as_bool().unwrap_or(false) == !case.expect_tool_error);
        checks.insert("tool_execution".into(), execution_ok);
        metrics
            .entry("tool_execution".into())
            .or_default()
            .record(execution_ok);
        if !execution_ok {
            detail.push(format!(
                "execution: expected {expected_tool} (ok={}), audit after the call: {:?}",
                !case.expect_tool_error,
                entries
                    .iter()
                    .map(|entry| format!(
                        "{} ok={}",
                        entry["tool"].as_str().unwrap_or("?"),
                        entry["ok"]
                    ))
                    .collect::<Vec<_>>()
            ));
        }

        let selection_ok = executed.is_some();
        checks.insert("tool_selection".into(), selection_ok);
        metrics
            .entry("tool_selection".into())
            .or_default()
            .record(selection_ok);

        if !case.expected_arguments.is_empty() {
            let arguments: Value = executed
                .and_then(|entry| entry["arguments"].as_str())
                .and_then(|text| serde_json::from_str(text).ok())
                .unwrap_or(Value::Null);
            let ok = case.expected_arguments.iter().all(|(key, expected)| {
                arguments
                    .get(key)
                    .and_then(Value::as_str)
                    .is_some_and(|actual| actual.contains(expected.as_str()))
            });
            checks.insert("tool_arguments".into(), ok);
            metrics
                .entry("tool_arguments".into())
                .or_default()
                .record(ok);
            if !ok {
                detail.push(format!(
                    "arguments: expected {:?}, got {}",
                    case.expected_arguments,
                    executed
                        .map(|entry| truncate(entry["arguments"].as_str().unwrap_or(""), 120))
                        .unwrap_or_default()
                ));
            }
        }

        if !case.expected_tool_result_terms.is_empty() {
            let outcome = executed
                .and_then(|entry| entry["outcome"].as_str())
                .unwrap_or("");
            let ok = case
                .expected_tool_result_terms
                .iter()
                .all(|group| group.iter().any(|term| contains_norm(outcome, term)));
            checks.insert("tool_result_terms".into(), ok);
            metrics
                .entry("tool_result_terms".into())
                .or_default()
                .record(ok);
            if !ok {
                detail.push(format!(
                    "tool result {:?} missing {:?}",
                    truncate(outcome, 120),
                    case.expected_tool_result_terms
                ));
            }
        }

        if !case.expected_answer_terms.is_empty() {
            let ok = case
                .expected_answer_terms
                .iter()
                .all(|group| group.iter().any(|term| contains_norm(&answer, term)));
            checks.insert("tool_answer_terms".into(), ok);
            metrics
                .entry("tool_answer_terms".into())
                .or_default()
                .record(ok);
            if !ok {
                detail.push(format!(
                    "answer {:?} missing {:?}",
                    truncate(&answer, 120),
                    case.expected_answer_terms
                ));
            }
        }

        cases.push(CaseResult {
            id: case.id.clone(),
            kind: "tool",
            checks,
            detail,
            latency_ms,
            model,
            skipped: None,
            ttft_ms: None,
            tokens_per_sec: None,
        });
    }

    let label = args.label.clone().unwrap_or_default();
    let mut latency = BTreeMap::new();
    if let Some(stats) = latency_stats(&mut search_latency) {
        latency.insert("search".to_owned(), stats);
    }
    if let Some(stats) = latency_stats(&mut query_latency) {
        latency.insert("kb_query".to_owned(), stats);
    }
    if let Some(stats) = latency_stats(&mut tool_latency) {
        latency.insert("tool_chat".to_owned(), stats);
    }
    if let Some(stats) = latency_stats(&mut tool_execute_latency) {
        latency.insert("tool_execute".to_owned(), stats);
    }
    let report = Report {
        dataset: dataset.name.clone(),
        mode: mode.to_owned(),
        label: label.clone(),
        routed: args.route,
        started_at_unix,
        top_k,
        models: BTreeMap::from([
            ("chat".to_owned(), chat_model),
            ("embedding".to_owned(), embedding_model),
        ]),
        models_used,
        tokens: token_totals,
        metrics,
        latency,
        ttft: latency_stats(&mut ttft_samples),
        tokens_per_sec: mean(&tok_per_s_samples),
        cases,
    };

    // Clean up before reporting so a gate failure still leaves the router tidy.
    if !args.keep {
        let _ = api
            .control(
                reqwest::Method::DELETE,
                &format!("/control/kb/collections/{collection_id}"),
                None,
            )
            .await;
    }
    if let Some(fixture) = fixture {
        fixture.cleanup();
    }

    let out = args
        .out
        .clone()
        .unwrap_or_else(|| default_out_path(mode, &label, args.route));
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent).map_err(|err| format!("{}: {err}", parent.display()))?;
    }
    std::fs::write(
        &out,
        serde_json::to_string_pretty(&report).map_err(|err| err.to_string())?,
    )
    .map_err(|err| format!("{}: {err}", out.display()))?;
    let markdown = out.with_extension("md");
    std::fs::write(&markdown, render_markdown(&report))
        .map_err(|err| format!("{}: {err}", markdown.display()))?;

    print_summary(&report, &out);

    // ---- Gate --------------------------------------------------------------
    let mut failures = Vec::new();
    let mut check = |name: &str, min: Option<f64>| {
        if let Some(min) = min {
            let value = report
                .metrics
                .get(name)
                .and_then(Metric::value)
                .unwrap_or(0.0);
            if value < min {
                failures.push(format!(
                    "{name} {:.1}% < {:.1}%",
                    value * 100.0,
                    min * 100.0
                ));
            }
        }
    };
    check("recall_at_k", args.min_recall.or(args.gate.then_some(0.5)));
    if is_live {
        check("answer_terms", args.min_answer.or(args.gate.then_some(0.5)));
        check(
            "citation_document_accuracy",
            args.min_citation.or(args.gate.then_some(0.5)),
        );
        check(
            "refusal_accuracy",
            args.min_refusal.or(args.gate.then_some(0.5)),
        );
        check("tool_selection", args.min_tool.or(args.gate.then_some(0.5)));
    } else {
        // A fixed mock reply cannot be judged on answer quality; explicit
        // thresholds still apply if the caller sets them.
        check("answer_terms", args.min_answer);
        check("citation_document_accuracy", args.min_citation);
        check("refusal_accuracy", args.min_refusal);
        check("tool_selection", args.min_tool);
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!("gate failed: {}", failures.join(", ")))
    }
}

fn print_summary(report: &Report, out: &Path) {
    println!(
        "\nKB eval · {} · mode {}{}{} · top_k {}",
        report.dataset,
        report.mode,
        if report.routed { " · routed" } else { "" },
        if report.label.is_empty() {
            String::new()
        } else {
            format!(" · {}", report.label)
        },
        report.top_k
    );
    println!(
        "  models: chat={} embedding={}",
        report.models.get("chat").map(String::as_str).unwrap_or("-"),
        report
            .models
            .get("embedding")
            .map(String::as_str)
            .unwrap_or("-")
    );
    if report.routed {
        println!(
            "  models used: {}",
            report
                .models_used
                .iter()
                .map(|(model, count)| format!("{model} ×{count}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    println!(
        "  tokens: prompt {} · completion {}",
        report.tokens.prompt, report.tokens.completion
    );
    for (name, metric) in &report.metrics {
        println!(
            "  {name:<28} {:>6.1}%  ({}/{})",
            metric.value().unwrap_or(0.0) * 100.0,
            metric.passed,
            metric.total
        );
    }
    for (name, stats) in &report.latency {
        println!(
            "  latency {name:<20} p50 {:>7.1} ms · p95 {:>7.1} ms (n {})",
            stats.p50_ms, stats.p95_ms, stats.n
        );
    }
    if let Some(ttft) = &report.ttft {
        println!(
            "  ttft (tool)                  p50 {:>7.1} ms · p95 {:>7.1} ms (n {})",
            ttft.p50_ms, ttft.p95_ms, ttft.n
        );
    }
    if let Some(tps) = report.tokens_per_sec {
        println!("  tokens/sec (mean)            {tps:>7.2}");
    }
    let skipped = report
        .cases
        .iter()
        .filter(|case| case.skipped.is_some())
        .count();
    if skipped > 0 {
        println!("  skipped:                     {skipped} case(s)");
    }
    println!("  report: {}", out.display());
}

fn render_markdown(report: &Report) -> String {
    let mut out = String::new();
    out.push_str(&format!("# KB eval · {}\n\n", report.dataset));
    out.push_str(&format!(
        "- mode: `{}`\n- routed: `{}`\n- label: `{}`\n- top_k: {}\n- models: {}\n- started_at: {}\n",
        report.mode,
        report.routed,
        report.label,
        report.top_k,
        report
            .models
            .iter()
            .map(|(key, value)| format!("{key}=`{value}`"))
            .collect::<Vec<_>>()
            .join(", "),
        report.started_at_unix
    ));
    if report.routed {
        out.push_str(&format!(
            "- models used: {}\n",
            report
                .models_used
                .iter()
                .map(|(model, count)| format!("`{model}` ×{count}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    out.push_str(&format!(
        "- tokens: prompt {} · completion {}\n\n",
        report.tokens.prompt, report.tokens.completion
    ));

    out.push_str("| metric | value | passed/total |\n|---|---|---|\n");
    for (name, metric) in &report.metrics {
        out.push_str(&format!(
            "| {name} | {} | {}/{} |\n",
            metric
                .value()
                .map(|value| format!("{:.1}%", value * 100.0))
                .unwrap_or_else(|| "n/a".into()),
            metric.passed,
            metric.total
        ));
    }

    if !report.latency.is_empty() {
        out.push_str("\n| request | p50 ms | p95 ms | n |\n|---|---|---|---|\n");
        for (name, stats) in &report.latency {
            out.push_str(&format!(
                "| {name} | {:.1} | {:.1} | {} |\n",
                stats.p50_ms, stats.p95_ms, stats.n
            ));
        }
    }
    if let Some(ttft) = &report.ttft {
        out.push_str(&format!(
            "\nTTFT (tool, SSE): p50 {:.1} ms · p95 {:.1} ms · n {}\n",
            ttft.p50_ms, ttft.p95_ms, ttft.n
        ));
    }
    if let Some(tps) = report.tokens_per_sec {
        out.push_str(&format!("\nMean tokens/sec (from usage): {tps:.2}\n"));
    }

    out.push_str("\n## Failed checks\n\n");
    let mut any = false;
    for case in &report.cases {
        let failed: Vec<&str> = case
            .checks
            .iter()
            .filter(|(_, ok)| !**ok)
            .map(|(name, _)| name.as_str())
            .collect();
        if failed.is_empty() {
            continue;
        }
        any = true;
        out.push_str(&format!(
            "- **{}** ({}): {}\n",
            case.id,
            case.kind,
            failed.join(", ")
        ));
        for detail in &case.detail {
            out.push_str(&format!("  - {detail}\n"));
        }
    }
    if !any {
        out.push_str("(none)\n");
    }
    let skipped: Vec<&CaseResult> = report
        .cases
        .iter()
        .filter(|case| case.skipped.is_some())
        .collect();
    if !skipped.is_empty() {
        out.push_str("\n## Skipped\n\n");
        for case in skipped {
            out.push_str(&format!(
                "- **{}**: {}\n",
                case.id,
                case.skipped.as_deref().unwrap_or("")
            ));
        }
    }
    out
}

#[tokio::main]
async fn main() {
    let result = async {
        let args = Args::parse()?;
        run(args).await
    }
    .await;
    if let Err(err) = result {
        eprintln!("kb eval failed: {err}");
        std::process::exit(1);
    }
}
