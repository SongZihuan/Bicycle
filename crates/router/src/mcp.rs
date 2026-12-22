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
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use axum::{Json, extract::State};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{Mutex, oneshot},
    task::JoinHandle,
    time::timeout,
};

use crate::{config::McpConfig, http::AppState, tools::ToolSpec};

/// Prefix of every MCP-provided tool name.
pub const TOOL_PREFIX: &str = "mcp";
/// Protocol version sent in `initialize`; the server's answer is accepted.
const PROTOCOL_VERSION: &str = "2025-06-18";
const INIT_TIMEOUT: Duration = Duration::from_secs(10);
const CALL_TIMEOUT: Duration = Duration::from_secs(120);

type Pending = BTreeMap<u64, oneshot::Sender<Result<Value, String>>>;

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

/// `GET /control/mcp`: connected servers and their tools.
pub async fn status(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Result<Json<Vec<McpServerStatus>>, axum::response::Response> {
    crate::control_api::authorize(&state, &headers)?;
    Ok(Json(state.mcp.status()))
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
    pub async fn call(&self, name: &str, arguments: &Value) -> Option<Result<String, String>> {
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
                        Err(text)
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
    async fn spawn(name: &str, config: &crate::config::McpServerConfig) -> Result<Self, String> {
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
        let mut child = command
            .spawn()
            .map_err(|err| format!("cannot start {:?}: {err}", config.command))?;
        let stdin = child.stdin.take().ok_or("child has no stdin")?;
        let stdout = child.stdout.take().ok_or("child has no stdout")?;
        let stderr = child.stderr.take().ok_or("child has no stderr")?;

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
    async fn request(&self, method: &str, params: Value, wait: Duration) -> Result<Value, String> {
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
            Ok(Ok(Err(message))) => Err(message),
            Ok(Err(_)) => Err("MCP server closed the connection".into()),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(format!("MCP `{method}` timed out"))
            }
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        self.send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
            .await
    }

    async fn send(&self, message: &Value) -> Result<(), String> {
        let mut line = message.to_string();
        line.push('\n');
        let mut stdin = self.stdin.lock().await;
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|err| err.to_string())?;
        stdin.flush().await.map_err(|err| err.to_string())
    }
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
            Some(error) => Err(error.to_string()),
            None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
        };
        let _ = sender.send(outcome);
    }
    let leftover = std::mem::take(&mut *pending.lock().await);
    for (_, sender) in leftover {
        let _ = sender.send(Err("MCP server closed the connection".into()));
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
fn content_text(result: &Value) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::McpServerConfig;

    fn config(command: &str, args: &[&str]) -> McpConfig {
        let mut servers = BTreeMap::new();
        servers.insert(
            "fake".to_owned(),
            McpServerConfig {
                command: command.to_owned(),
                args: args.iter().map(|arg| (*arg).to_owned()).collect(),
                ..McpServerConfig::default()
            },
        );
        McpConfig { servers }
    }

    #[test]
    fn content_blocks_are_joined() {
        let result = json!({
            "content": [
                { "type": "text", "text": "第一行" },
                { "type": "text", "text": "第二行" }
            ]
        });
        assert_eq!(content_text(&result), "第一行\n第二行");
        assert_eq!(content_text(&json!({ "foo": 1 })), r#"{"foo":1}"#);
    }

    #[tokio::test]
    async fn unavailable_servers_are_skipped() {
        let manager = McpManager::connect(&config("/definitely/not/a/binary", &[])).await;
        assert!(manager.tool_specs().is_empty());
        assert!(manager.call("mcp__fake__echo", &json!({})).await.is_none());
    }

    /// A throwaway stdio MCP server: `initialize`, `tools/list`, `tools/call`.
    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_server_tools_are_registered_and_called() {
        let dir = std::env::temp_dir().join(format!(
            "bicycle-mcp-{}-{}",
            std::process::id(),
            bicycle_protocol::session::new_request_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-mcp.sh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*) echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"1"}}}' ;;
    *'"tools/list"'*) echo '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo","description":"echo back","inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}}]}}' ;;
    *'"tools/call"'*) echo '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"echo: hi"}],"isError":false}}' ;;
  esac
done
"#,
        )
        .unwrap();

        let manager = McpManager::connect(&config("sh", &[script.to_str().unwrap()])).await;
        let specs = manager.tool_specs();
        assert_eq!(specs.len(), 1, "{specs:?}");
        assert_eq!(specs[0].name, "mcp__fake__echo");
        assert_eq!(specs[0].parameters["required"][0], "text");

        let result = manager
            .call("mcp__fake__echo", &json!({ "text": "hi" }))
            .await
            .expect("tool is registered");
        assert_eq!(result.unwrap(), "echo: hi");

        std::fs::remove_dir_all(dir).ok();
    }
}
