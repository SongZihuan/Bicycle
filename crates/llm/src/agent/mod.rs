//! Agent loop, tool envelope and progress events.
//!
//! The loop is provider-agnostic: [`Agent`] owns a [`ChatProvider`], a
//! sandboxed [`Workspace`](crate::workspace::Workspace) and a budgeted
//! [`ContextManager`](crate::context::ContextManager).

pub mod grammar;
pub mod r#loop;
pub mod profile;
#[cfg(feature = "store")]
pub mod store;
pub mod tools;

pub use r#loop::{
    Agent, AgentError, AgentEvent, AgentOptions, AgentOutcome, DeepReadOutcome,
    MAX_DEEP_READ_BYTES, NoTools, ToolCall, ToolError, Toolset,
};
pub use profile::{
    AgentInput, AgentProfile, DEFAULT_AGENT_ID, ID_MAX_LEN, MAX_TOOL_ROUNDS, NAME_MAX_CHARS,
    PROMPT_MAX_CHARS,
};
pub use tools::{
    Envelope, ToolChoice, ToolPolicy, ToolSpec, builtin_tool_specs, parse_envelope, protocol_prompt,
};
