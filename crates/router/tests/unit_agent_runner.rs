//! Unit tests extracted from `src/` module `agent::runner`.
//! Source module: `agent::runner`

use bicycle_router::agent::runner::read_file;
use bicycle_router::agent::runner::*;
use bicycle_router::agent::{mcp::McpError, workspace::WorkspaceError};
use std::path::PathBuf;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "bicycle-agent-{name}-{}-{}",
        std::process::id(),
        bicycle_protocol::session::new_request_id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn read_file_stays_inside_the_workspace() {
    let root = temp_dir("read");
    std::fs::write(root.join("notes.txt"), "年假 10 天").unwrap();
    let outside = root.parent().unwrap().join(format!(
        "outside-{}.txt",
        bicycle_protocol::session::new_request_id()
    ));
    std::fs::write(&outside, "secret").unwrap();

    let text = read_file(&root, &serde_json::json!({ "path": "notes.txt" })).unwrap();
    assert_eq!(text, "年假 10 天");

    let escaped = read_file(
        &root,
        &serde_json::json!({ "path": format!("../{}", outside.file_name().unwrap().to_string_lossy()) }),
    );
    assert!(escaped.unwrap_err().to_string().contains("escapes"));

    let missing = read_file(&root, &serde_json::json!({ "path": "nope.txt" }));
    assert!(missing.is_err());

    std::fs::remove_dir_all(root).ok();
    std::fs::remove_file(outside).ok();
}

#[test]
fn tool_error_preserves_domain_error_chain() {
    let io_err = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
    let err = ToolError::Workspace(WorkspaceError::OpenPath {
        path: "secret.txt".to_owned(),
        source: io_err,
    });
    assert_eq!(err.to_string(), "cannot open \"secret.txt\": denied");
    // Transparent variants pass the chain through to the underlying `io::Error`.
    let root = std::error::Error::source(&err).expect("io error is exposed");
    assert_eq!(
        root.downcast_ref::<std::io::Error>().map(|err| err.kind()),
        Some(std::io::ErrorKind::PermissionDenied)
    );

    let mcp: ToolError = McpError::Closed.into();
    assert_eq!(mcp.to_string(), "MCP server closed the connection");
}
