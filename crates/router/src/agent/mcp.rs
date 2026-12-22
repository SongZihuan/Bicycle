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
/// Upper bound on `tools/list` pages so a looping `nextCursor` cannot hang startup.
const MAX_LIST_PAGES: usize = 16;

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
        let stdin = Arc::new(Mutex::new(stdin));
        let reader = tokio::spawn(read_loop(
            BufReader::new(stdout),
            stdin.clone(),
            pending.clone(),
        ));
        let stderr = tokio::spawn(stderr_loop(name.to_owned(), BufReader::new(stderr)));
        let connection = Connection {
            stdin,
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

        let mut tools: Vec<(ToolSpec, String)> = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_LIST_PAGES {
            let params = match &cursor {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let listed = connection
                .request("tools/list", params, INIT_TIMEOUT)
                .await?;
            if let Some(items) = listed.get("tools").and_then(Value::as_array) {
                for tool in items {
                    let Some(tool_name) = tool
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|name| !name.is_empty())
                    else {
                        continue;
                    };
                    let spec = ToolSpec {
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
                    };
                    if !tools.iter().any(|(existing, _)| existing.name == spec.name) {
                        tools.push((spec, tool_name.to_owned()));
                    }
                }
            }
            cursor = listed
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }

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
    stdin: SharedStdin,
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
        write_json(&self.stdin, message).await
    }
}

type SharedStdin = Arc<Mutex<ChildStdin>>;

/// Serialize and write one JSON-RPC line under the stdin lock.
async fn write_json(stdin: &SharedStdin, message: &Value) -> Result<(), McpError> {
    let mut line = message.to_string();
    line.push('\n');
    let mut writer = stdin.lock().await;
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

/// Convert a JSON-RPC error object into a structured error.
fn rpc_error(value: &Value) -> McpError {
    let code = value.get("code").and_then(Value::as_i64).unwrap_or(0);
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string());
    McpError::Rpc { code, message }
}

/// Resolve responses by id until the server's stdout closes.
///
/// Server-initiated `ping` requests are answered and other unsupported
/// server requests get `-32601` (never ignored, or the server blocks waiting
/// for a reply); notifications need no response.
async fn read_loop(
    stdout: BufReader<ChildStdout>,
    stdin: SharedStdin,
    pending: Arc<Mutex<Pending>>,
) {
    let mut lines = stdout.lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(method) = message.get("method").and_then(Value::as_str) {
            if let Some(id) = message.get("id").filter(|id| !id.is_null()) {
                let response = if method == "ping" {
                    json!({ "jsonrpc": "2.0", "id": id, "result": {} })
                } else {
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32601,
                            "message": format!("unsupported method {method:?}"),
                        },
                    })
                };
                if write_json(&stdin, &response).await.is_err() {
                    break;
                }
            }
            continue;
        }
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
    use super::content_text;
    use super::rpc_error;
    use super::*;
    use crate::config::{McpConfig, McpServerConfig};
    use serde_json::json;
    use std::collections::BTreeMap;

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

    #[cfg(unix)]
    fn fake_server_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bicycle-mcp-{tag}-{}-{}",
            std::process::id(),
            bicycle_protocol::session::new_request_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_server_tools_are_registered_and_called() {
        let dir = fake_server_dir("basic");
        let script = dir.join("fake-mcp.sh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
id_of() { echo "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }
while IFS= read -r line; do
  id=$(id_of "$line")
  case "$line" in
    *'"initialize"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{\"tools\":{}},\"serverInfo\":{\"name\":\"fake\",\"version\":\"1\"}}}" ;;
    *'"tools/list"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"echo\",\"description\":\"echo back\",\"inputSchema\":{\"type\":\"object\",\"properties\":{\"text\":{\"type\":\"string\"}},\"required\":[\"text\"]}}]}}" ;;
    *'"tools/call"'*)
      val=$(echo "$line" | sed -n 's/.*"text":"\([^"]*\)".*/\1/p')
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"echo: $val\"}],\"isError\":false}}" ;;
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

        drop(manager);
        std::fs::remove_dir_all(dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn server_pagination_and_incoming_requests_are_handled() {
        let dir = fake_server_dir("pages");
        let script = dir.join("fake-mcp.sh");
        let log = dir.join("replies.log");
        std::fs::write(
            &script,
            r#"#!/bin/sh
id_of() { echo "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }
while IFS= read -r line; do
  case "$line" in
    *'"method":'*)
      id=$(id_of "$line")
      case "$line" in
        *'"initialize"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"serverInfo\":{\"name\":\"fake\",\"version\":\"1\"}}}" ;;
        *'"notifications/initialized"'*)
          printf '%s\n' '{"jsonrpc":"2.0","id":999,"method":"ping"}' '{"jsonrpc":"2.0","id":1000,"method":"roots/list"}' ;;
        *'"tools/list"'*)
          case "$line" in
            *'"cursor":"page-2"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"beta\",\"description\":\"b\",\"inputSchema\":{\"type\":\"object\"}},{\"name\":\"\",\"description\":\"empty\"},{\"name\":\"alpha\",\"description\":\"dup\"}]}}" ;;
            *) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"alpha\",\"description\":\"a\",\"inputSchema\":{\"type\":\"object\"}}],\"nextCursor\":\"page-2\"}}" ;;
          esac ;;
      esac ;;
    *)
      printf '%s\n' "$line" >> "$FAKE_LOG" ;;
  esac
done
"#,
        )
        .unwrap();

        let mut cfg = config("sh", &[script.to_str().unwrap()]);
        cfg.servers
            .get_mut("fake")
            .unwrap()
            .env
            .insert("FAKE_LOG".into(), log.to_str().unwrap().to_owned());

        let manager = McpManager::connect(&cfg).await;
        let specs = manager.tool_specs();
        let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["mcp__fake__alpha", "mcp__fake__beta"],
            "{specs:?}"
        );

        let mut replies = String::new();
        for _ in 0..50 {
            replies = std::fs::read_to_string(&log).unwrap_or_default();
            if replies.contains("\"id\":999") && replies.contains("-32601") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let parsed: Vec<Value> = replies
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let pong = parsed.iter().find(|v| v.get("id") == Some(&json!(999)));
        assert_eq!(
            pong.and_then(|v| v.get("result")),
            Some(&json!({})),
            "{replies}"
        );
        let rejected = parsed.iter().find(|v| v.get("id") == Some(&json!(1000)));
        assert_eq!(
            rejected
                .and_then(|v| v.get("error"))
                .and_then(|e| e.get("code")),
            Some(&json!(-32601)),
            "{replies}"
        );

        drop(manager);
        std::fs::remove_dir_all(dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn concurrent_calls_errors_and_disconnects_are_isolated() {
        let dir = fake_server_dir("concurrent");
        let script = dir.join("fake-mcp.sh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
id_of() { echo "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }
first_id=""
while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*)
      id=$(id_of "$line")
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"serverInfo\":{\"name\":\"fake\",\"version\":\"1\"}}}" ;;
    *'"tools/list"'*)
      id=$(id_of "$line")
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"echo\",\"description\":\"e\",\"inputSchema\":{\"type\":\"object\"}}]}}" ;;
    *'"tools/call"'*)
      id=$(id_of "$line")
      val=$(echo "$line" | sed -n 's/.*"text":"\([^"]*\)".*/\1/p')
      case "$val" in
        close) exit 0 ;;
        tool_fail) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"权限不足\"}],\"isError\":true}}" ;;
        rpc_fail) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"error\":{\"code\":-32001,\"message\":\"bad input\"}}" ;;
        alpha) first_id="$id" ;;
        beta)
          echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"got:beta\"}]}}"
          if [ -n "$first_id" ]; then
            echo "{\"jsonrpc\":\"2.0\",\"id\":$first_id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"got:alpha\"}]}}"
            first_id=""
          fi ;;
        *) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"got:$val\"}]}}" ;;
      esac ;;
  esac
done
"#,
        )
        .unwrap();

        let manager = McpManager::connect(&config("sh", &[script.to_str().unwrap()])).await;
        let arg_a = json!({ "text": "alpha" });
        let arg_b = json!({ "text": "beta" });
        let (a, b) = tokio::join!(
            manager.call("mcp__fake__echo", &arg_a),
            manager.call("mcp__fake__echo", &arg_b),
        );
        assert_eq!(a.unwrap().unwrap(), "got:alpha");
        assert_eq!(b.unwrap().unwrap(), "got:beta");

        let tool_err = manager
            .call("mcp__fake__echo", &json!({ "text": "tool_fail" }))
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(tool_err, McpError::ToolFailed(ref text) if text == "权限不足"));

        let rpc_err = manager
            .call("mcp__fake__echo", &json!({ "text": "rpc_fail" }))
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(
            rpc_err,
            McpError::Rpc { code: -32001, ref message } if message == "bad input"
        ));

        let closed = timeout(Duration::from_secs(5), async {
            manager
                .call("mcp__fake__echo", &json!({ "text": "close" }))
                .await
        })
        .await
        .expect("must not hang until CALL_TIMEOUT")
        .unwrap()
        .unwrap_err();
        assert!(matches!(closed, McpError::Closed));

        drop(manager);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn tool_failures_stay_verbatim_and_rpc_errors_are_structured() {
        let tool_err = McpError::ToolFailed("权限不足".to_owned());
        assert_eq!(tool_err.to_string(), "权限不足");
        assert!(std::error::Error::source(&tool_err).is_none());

        let err = rpc_error(&json!({ "code": -32601, "message": "method not found" }));
        assert!(matches!(
            &err,
            McpError::Rpc { code: -32601, message } if message == "method not found"
        ));
        assert_eq!(err.to_string(), "MCP error -32601: method not found");
    }
}
