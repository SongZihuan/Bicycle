//! MCP client: external tool servers offered to the agent.
//!
//! Transport and protocol are handled by the official [`rmcp`] SDK over
//! stdio, the common case for local MCP servers. Each server is spawned at
//! startup, initialized, and its `tools/list` cached; `tools/call` is
//! forwarded on demand.
//!
//! Tool names are namespaced `mcp__<server>__<tool>` so they never collide
//! with client tools or the agent's built-in tools. A server that fails to
//! start is logged and skipped: the agent keeps working without it.

use std::{collections::BTreeMap, io, path::PathBuf, process::Stdio, sync::Arc, time::Duration};

use rmcp::{
    RoleClient, ServiceExt,
    model::{CallToolRequestParams, CallToolResult, ContentBlock, Tool as RmcpTool},
    service::{ClientInitializeError, RunningService, ServiceError},
    transport::child_process::TokioChildProcess,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{io::AsyncBufReadExt, process::Command, time::timeout};

use crate::agent::{ToolError, ToolSpec, Toolset};

/// External MCP tool servers, keyed by name.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    pub servers: BTreeMap<String, McpServerConfig>,
}

/// One stdio MCP server.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerConfig {
    /// Executable to spawn; empty disables the entry.
    pub command: String,
    pub args: Vec<String>,
    /// Extra environment variables for the child process.
    pub env: BTreeMap<String, String>,
    /// Working directory of the child process.
    pub cwd: Option<PathBuf>,
}

/// Prefix of every MCP-provided tool name.
pub const TOOL_PREFIX: &str = "mcp";
const INIT_TIMEOUT: Duration = Duration::from_secs(10);
const CALL_TIMEOUT: Duration = Duration::from_secs(120);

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
    #[error("MCP server closed the connection")]
    Closed,
    #[error("MCP `{method}` timed out")]
    Timeout { method: String },
    #[error("MCP error {code}: {message}")]
    Rpc { code: i64, message: String },
    #[error("MCP protocol error: {0}")]
    Protocol(String),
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
#[derive(Default)]
pub struct McpManager {
    servers: Vec<McpServer>,
}

impl std::fmt::Debug for McpManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpManager")
            .field("servers", &self.servers.len())
            .finish()
    }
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
            let mut params = CallToolRequestParams::new(tool_name.clone());
            if let Some(arguments) = arguments.as_object() {
                params = params.with_arguments(arguments.clone());
            }
            let result = timeout(CALL_TIMEOUT, server.client.call_tool(params)).await;
            return Some(match result {
                Ok(Ok(result)) => {
                    let text = content_text(&result);
                    if result.is_error.unwrap_or(false) {
                        Err(McpError::ToolFailed(text))
                    } else {
                        Ok(text)
                    }
                }
                Ok(Err(err)) => Err(service_error(err)),
                Err(_) => Err(McpError::Timeout {
                    method: "tools/call".to_owned(),
                }),
            });
        }
        None
    }
}

/// [`Toolset`] adapter over connected MCP servers.
#[derive(Clone, Default)]
pub struct McpTools {
    manager: Arc<McpManager>,
}

impl McpTools {
    pub fn new(manager: Arc<McpManager>) -> Self {
        Self { manager }
    }

    pub fn manager(&self) -> &McpManager {
        &self.manager
    }
}

impl Toolset for McpTools {
    fn specs(&self) -> Vec<ToolSpec> {
        self.manager.tool_specs()
    }

    async fn execute(&self, name: &str, arguments: &Value) -> Result<String, ToolError> {
        match self.manager.call(name, arguments).await {
            Some(Ok(output)) => Ok(output),
            Some(Err(err)) => Err(ToolError::Failed(err.to_string())),
            None => Err(ToolError::UnknownTool {
                name: name.to_owned(),
            }),
        }
    }
}

/// One connected MCP server.
struct McpServer {
    name: String,
    /// Tool spec plus the server-side tool name.
    tools: Vec<(ToolSpec, String)>,
    client: RunningService<RoleClient, ()>,
}

impl McpServer {
    async fn spawn(name: &str, config: &McpServerConfig) -> Result<Self, McpError> {
        let mut command = Command::new(&config.command);
        command.args(&config.args).envs(&config.env);
        if let Some(cwd) = &config.cwd {
            command.current_dir(cwd);
        }

        let (transport, stderr) = TokioChildProcess::builder(command)
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| McpError::Spawn {
                command: config.command.clone(),
                source,
            })?;
        if let Some(stderr) = stderr {
            tokio::spawn(stderr_loop(
                name.to_owned(),
                tokio::io::BufReader::new(stderr),
            ));
        }

        let client = timeout(INIT_TIMEOUT, ().serve(transport))
            .await
            .map_err(|_| McpError::Timeout {
                method: "initialize".to_owned(),
            })?
            .map_err(init_error)?;

        let listed = timeout(INIT_TIMEOUT, client.list_all_tools())
            .await
            .map_err(|_| McpError::Timeout {
                method: "tools/list".to_owned(),
            })?
            .map_err(service_error)?;

        let mut tools: Vec<(ToolSpec, String)> = Vec::new();
        for tool in listed {
            if tool.name.is_empty() {
                continue;
            }
            let spec = tool_spec(name, &tool);
            if !tools.iter().any(|(existing, _)| existing.name == spec.name) {
                tools.push((spec, tool.name.into_owned()));
            }
        }

        Ok(Self {
            name: name.to_owned(),
            tools,
            client,
        })
    }
}

/// Namespaced router tool spec for one SDK tool.
fn tool_spec(server: &str, tool: &RmcpTool) -> ToolSpec {
    ToolSpec {
        name: format!("{TOOL_PREFIX}__{server}__{}", tool.name),
        description: tool.description.as_deref().unwrap_or("").to_owned(),
        parameters: Value::Object((*tool.input_schema).clone()),
    }
}

/// Map an SDK service error onto the router's MCP error surface.
fn service_error(err: ServiceError) -> McpError {
    match err {
        ServiceError::McpError(data) => McpError::Rpc {
            code: i64::from(data.code.0),
            message: data.message.into_owned(),
        },
        ServiceError::TransportClosed | ServiceError::Cancelled { .. } => McpError::Closed,
        ServiceError::Timeout { .. } => McpError::Timeout {
            method: "request".to_owned(),
        },
        other => McpError::Protocol(other.to_string()),
    }
}

/// Map an initialization failure onto the router's MCP error surface.
fn init_error(err: ClientInitializeError) -> McpError {
    match err {
        ClientInitializeError::ConnectionClosed(_) => McpError::Closed,
        other => McpError::Protocol(other.to_string()),
    }
}

/// Forward the server's stderr to the router log.
async fn stderr_loop(server: String, stderr: tokio::io::BufReader<tokio::process::ChildStderr>) {
    let mut lines = stderr.lines();
    while let Ok(Some(line)) = lines.next_line().await {
        tracing::debug!(server = %server, %line, "MCP server stderr");
    }
}

/// Text of a `tools/call` result: its text content blocks (other block kinds
/// are named), falling back to structured content.
fn content_text(result: &CallToolResult) -> String {
    if result.content.is_empty() {
        return match &result.structured_content {
            Some(value) => value.to_string(),
            None => String::new(),
        };
    }
    result
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::Text(text) => text.text.clone(),
            ContentBlock::Image(_) => "[image content]".to_owned(),
            ContentBlock::Audio(_) => "[audio content]".to_owned(),
            ContentBlock::Resource(_) => "[resource content]".to_owned(),
            ContentBlock::ResourceLink(_) => "[resource_link content]".to_owned(),
            _ => "[content]".to_owned(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::{ErrorCode, ErrorData};
    use serde_json::json;

    #[cfg(unix)]
    fn unique_suffix() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    }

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
        let result = CallToolResult::success(vec![
            ContentBlock::text("第一行"),
            ContentBlock::text("第二行"),
        ]);
        assert_eq!(content_text(&result), "第一行\n第二行");

        let mut structured = CallToolResult::success(Vec::new());
        structured.structured_content = Some(json!({ "foo": 1 }));
        assert_eq!(content_text(&structured), r#"{"foo":1}"#);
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
            unique_suffix()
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
    async fn server_pagination_and_missing_tool_names_are_handled() {
        let dir = fake_server_dir("pages");
        let script = dir.join("fake-mcp.sh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
id_of() { echo "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }
while IFS= read -r line; do
  id=$(id_of "$line")
  case "$line" in
    *'"initialize"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{\"tools\":{}},\"serverInfo\":{\"name\":\"fake\",\"version\":\"1\"}}}" ;;
    *'"tools/list"'*)
      case "$line" in
        *'"cursor":"page-2"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"beta\",\"description\":\"b\",\"inputSchema\":{\"type\":\"object\"}},{\"name\":\"\",\"description\":\"empty\",\"inputSchema\":{\"type\":\"object\"}},{\"name\":\"alpha\",\"description\":\"dup\",\"inputSchema\":{\"type\":\"object\"}}]}}" ;;
        *) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"alpha\",\"description\":\"a\",\"inputSchema\":{\"type\":\"object\"}}],\"nextCursor\":\"page-2\"}}" ;;
      esac ;;
  esac
done
"#,
        )
        .unwrap();

        let manager = McpManager::connect(&config("sh", &[script.to_str().unwrap()])).await;
        let specs = manager.tool_specs();
        let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["mcp__fake__alpha", "mcp__fake__beta"],
            "{specs:?}"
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
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{\"tools\":{}},\"serverInfo\":{\"name\":\"fake\",\"version\":\"1\"}}}" ;;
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

        let err = service_error(ServiceError::McpError(ErrorData {
            code: ErrorCode(-32601),
            message: "method not found".into(),
            data: None,
        }));
        assert!(matches!(
            &err,
            McpError::Rpc { code: -32601, message } if message == "method not found"
        ));
        assert_eq!(err.to_string(), "MCP error -32601: method not found");

        assert!(matches!(
            service_error(ServiceError::TransportClosed),
            McpError::Closed
        ));
    }
}
