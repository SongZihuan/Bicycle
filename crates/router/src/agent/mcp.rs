//! MCP client: external tool servers registered into the router tool table.
//!
//! Transport is stdio (JSON-RPC 2.0, one JSON object per line), the common
//! case for local MCP servers. Each server is spawned at startup, initialized,
//! and its `tools/list` cached; `tools/call` is forwarded on demand.
//!
//! Tool names are namespaced `mcp__<server>__<tool>` so they never collide
//! with client tools or the router's built-in tools (`read_file`,
//! `kb_search`). A server that fails to start is logged and skipped: the
//! router keeps working without it.

use std::{
    collections::BTreeMap,
    io,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use serde::Serialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{Mutex, oneshot},
    task::JoinHandle,
    time::timeout,
};

use crate::{agent::tools::ToolSpec, config::McpConfig};
/// Prefix of every MCP-provided tool name.
pub const TOOL_PREFIX: &str = "mcp";
/// Protocol version sent in `initialize`; the server's answer is accepted.
const PROTOCOL_VERSION: &str = "2025-06-18";
const INIT_TIMEOUT: Duration = Duration::from_secs(10);
const CALL_TIMEOUT: Duration = Duration::from_secs(120);

type Pending = BTreeMap<u64, oneshot::Sender<Result<Value, McpError>>>;

/// Failure from an MCP server, transport or tool call.
#[derive(Debug, thiserror::Error)]
pub enum McpError {
    /// Tool reported `isError: true`; payload is the tool's own output text.
    #[error("{0}")]
    ToolFailed(String),
    #[error("cannot start {command:?}: {source}")]
    Spawn {
        command: String,
        #[source]
        source: io::Error,
    },
    #[error("child has no {0}")]
    MissingPipe(&'static str),
    #[error("MCP server closed the connection")]
    Closed,
    #[error("MCP `{method}` timed out")]
    Timeout { method: String },
    #[error("MCP error {code}: {message}")]
    Rpc { code: i64, message: String },
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// One connected server in the `/control/mcp` snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpServerStatus {
    pub name: String,
    pub tools: Vec<McpToolStatus>,
}

/// One MCP tool in the `/control/mcp` snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpToolStatus {
    /// Namespaced name offered to models (`mcp__server__tool`).
    pub name: String,
    /// Name the server itself knows the tool by.
    pub server_name: String,
    pub description: String,
}

/// All configured MCP servers, connected (or skipped) at startup.
#[derive(Debug, Default)]
pub struct McpManager {
    servers: Vec<McpServer>,
}

impl McpManager {
    /// Spawn and initialize every configured server.
    ///
    /// Never fails: a broken server is logged and left out, so one bad entry
    /// cannot take the router down.
    pub async fn connect(config: &McpConfig) -> Self {
        let mut servers = Vec::new();
        for (name, server_config) in &config.servers {
            if server_config.command.trim().is_empty() {
                continue;
            }
            match McpServer::spawn(name, server_config).await {
                Ok(server) => {
                    tracing::info!(
                        server = name,
                        tools = server.tools.len(),
                        "MCP server connected"
                    );
                    servers.push(server);
                }
                Err(err) => tracing::warn!(server = name, %err, "MCP server unavailable"),
            }
        }
        Self { servers }
    }

    /// Every tool offered by the connected servers.
    pub fn tool_specs(&self) -> Vec<ToolSpec> {
        self.servers
            .iter()
            .flat_map(|server| server.tools.iter().map(|(spec, _)| spec.clone()))
            .collect()
    }

    /// Snapshot for `GET /control/mcp`.
    pub fn status(&self) -> Vec<McpServerStatus> {
        self.servers
            .iter()
            .map(|server| McpServerStatus {
                name: server.name.clone(),
                tools: server
                    .tools
                    .iter()
                    .map(|(spec, server_name)| McpToolStatus {
                        name: spec.name.clone(),
                        server_name: server_name.clone(),
                        description: spec.description.clone(),
                    })
                    .collect(),
            })
            .collect()
    }

    /// Call a namespaced MCP tool.
    ///
    /// `None` means no connected server owns that name; `Some(Err(..))` is a
    /// transport or tool error reported by the server.
    pub async fn call(&self, name: &str, arguments: &Value) -> Option<Result<String, McpError>> {
        for server in &self.servers {
            let Some((_, tool_name)) = server.tools.iter().find(|(spec, _)| spec.name == name)
            else {
                continue;
            };
            let result = server
                .connection
                .request(
                    "tools/call",
                    json!({ "name": tool_name, "arguments": arguments }),
                    CALL_TIMEOUT,
                )
                .await;
            return Some(match result {
                Ok(value) => {
                    let text = content_text(&value);
                    if value
                        .get("isError")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        Err(McpError::ToolFailed(text))
                    } else {
                        Ok(text)
                    }
                }
                Err(err) => Err(err),
            });
        }
        None
    }
}

/// One connected MCP server.
#[derive(Debug)]
struct McpServer {
    name: String,
    /// Tool spec plus the server-side tool name.
    tools: Vec<(ToolSpec, String)>,
    connection: Connection,
    /// Kept alive for the connection; `kill_on_drop` reaps it on shutdown.
    _child: Child,
    _reader: JoinHandle<()>,
    _stderr: JoinHandle<()>,
}

impl McpServer {
    async fn spawn(name: &str, config: &crate::config::McpServerConfig) -> Result<Self, McpError> {
        let mut command = Command::new(&config.command);
        command
            .args(&config.args)
            .envs(&config.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = &config.cwd {
            command.current_dir(cwd);
        }
        let mut child = command.spawn().map_err(|source| McpError::Spawn {
            command: config.command.clone(),
            source,
        })?;
        let stdin = child.stdin.take().ok_or(McpError::MissingPipe("stdin"))?;
        let stdout = child.stdout.take().ok_or(McpError::MissingPipe("stdout"))?;
        let stderr = child.stderr.take().ok_or(McpError::MissingPipe("stderr"))?;

        let pending: Arc<Mutex<Pending>> = Arc::new(Mutex::new(BTreeMap::new()));
        let reader = tokio::spawn(read_loop(BufReader::new(stdout), pending.clone()));
        let stderr = tokio::spawn(stderr_loop(name.to_owned(), BufReader::new(stderr)));
        let connection = Connection {
            stdin: Mutex::new(stdin),
            pending,
            next_id: AtomicU64::new(1),
        };

        connection
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {
                        "name": "bicycle-router",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
                INIT_TIMEOUT,
            )
            .await?;
        connection
            .notify("notifications/initialized", json!({}))
            .await?;

        let listed = connection
            .request("tools/list", json!({}), INIT_TIMEOUT)
            .await?;
        let tools = listed
            .get("tools")
            .and_then(Value::as_array)
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| {
                        let tool_name = tool.get("name").and_then(Value::as_str)?;
                        Some((
                            ToolSpec {
                                name: format!("{TOOL_PREFIX}__{name}__{tool_name}"),
                                description: tool
                                    .get("description")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                                parameters: tool
                                    .get("inputSchema")
                                    .cloned()
                                    .unwrap_or_else(|| json!({ "type": "object" })),
                            },
                            tool_name.to_owned(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();

        Ok(Self {
            name: name.to_owned(),
            tools,
            connection,
            _child: child,
            _reader: reader,
            _stderr: stderr,
        })
    }
}

/// JSON-RPC channel of one server.
#[derive(Debug)]
struct Connection {
    stdin: Mutex<ChildStdin>,
    pending: Arc<Mutex<Pending>>,
    next_id: AtomicU64,
}

impl Connection {
    async fn request(
        &self,
        method: &str,
        params: Value,
        wait: Duration,
    ) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(err) = self.send(&message).await {
            self.pending.lock().await.remove(&id);
            return Err(err);
        }
        match timeout(wait, rx).await {
            Ok(Ok(Ok(result))) => Ok(result),
            Ok(Ok(Err(err))) => Err(err),
            Ok(Err(_)) => Err(McpError::Closed),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(McpError::Timeout {
                    method: method.to_owned(),
                })
            }
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        self.send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
            .await
    }

    async fn send(&self, message: &Value) -> Result<(), McpError> {
        let mut line = message.to_string();
        line.push('\n');
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await?;
        Ok(())
    }
}

/// Convert a JSON-RPC error object into a structured error.
pub fn rpc_error(value: &Value) -> McpError {
    let code = value.get("code").and_then(Value::as_i64).unwrap_or(0);
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string());
    McpError::Rpc { code, message }
}

/// Resolve responses by id until the server's stdout closes.
async fn read_loop(stdout: BufReader<ChildStdout>, pending: Arc<Mutex<Pending>>) {
    let mut lines = stdout.lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        // Server-initiated requests and notifications are ignored in this
        // version; only responses carry an id we are waiting on.
        let Some(id) = message.get("id").and_then(Value::as_u64) else {
            continue;
        };
        let Some(sender) = pending.lock().await.remove(&id) else {
            continue;
        };
        let outcome = match message.get("error") {
            Some(error) => Err(rpc_error(error)),
            None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
        };
        let _ = sender.send(outcome);
    }
    let leftover = std::mem::take(&mut *pending.lock().await);
    for (_, sender) in leftover {
        let _ = sender.send(Err(McpError::Closed));
    }
}

/// Forward the server's stderr to the router log.
async fn stderr_loop(server: String, stderr: BufReader<tokio::process::ChildStderr>) {
    let mut lines = stderr.lines();
    while let Ok(Some(line)) = lines.next_line().await {
        tracing::debug!(server = %server, %line, "MCP server stderr");
    }
}

/// Text of a `tools/call` result: its text content blocks, else the raw JSON.
pub fn content_text(result: &Value) -> String {
    match result.get("content").and_then(Value::as_array) {
        Some(blocks) => blocks
            .iter()
            .filter_map(|block| match block.get("type").and_then(Value::as_str) {
                Some("text") => block.get("text").and_then(Value::as_str).map(str::to_owned),
                Some(other) => Some(format!("[{other} content]")),
                None => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        None => result.to_string(),
    }
}

