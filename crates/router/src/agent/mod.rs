//! Router-side agent domain: tool loop, tool protocol, MCP client, audit trail.
//!
//! - [`runner`]: policy- and budget-aware tool loop over the [`AgentHost`] port;
//! - `host` (crate-internal): `RouterAgentHost` adapter binding the loop to
//!   [`crate::state::AppState`] inference, KB retrieval, MCP and audit services;
//! - [`tools`]: OpenAI-compatible tool specs and the JSON envelope protocol;
//! - [`mcp`]: stdio MCP client and server tool registry;
//! - [`workspace`]: path-sandboxed file reads and directory listings;
//! - [`audit`]: durable SQLite audit log of tool executions.

pub mod audit;
mod host;
pub mod mcp;
pub mod policy;
pub mod runner;
pub mod tools;
pub mod workspace;

pub(crate) use host::{RouterAgentHost, session_workspace};
pub use policy::ToolPolicy;
pub use runner::{AgentHost, AgentOptions, AgentOutcome, ToolAudit, ToolError, run_agent_loop};
