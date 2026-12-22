//! Unit tests extracted from `src/` module `agent::mcp`.
//! Source module: `agent::mcp`

use bicycle_router::agent::mcp::content_text;
use bicycle_router::agent::mcp::rpc_error;
use bicycle_router::agent::mcp::*;
use bicycle_router::config::McpConfig;
use bicycle_router::config::McpServerConfig;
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
