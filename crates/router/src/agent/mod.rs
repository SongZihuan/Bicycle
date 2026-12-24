//! Router-side agent domain: tool loop, tool protocol, MCP client, audit trail.

pub mod audit;
pub mod mcp;
pub mod runner;
pub mod tools;
pub mod workspace;

pub use runner::*;
