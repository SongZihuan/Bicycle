//! Agent loop, tool envelope and progress events.
//!
//! The loop is provider-agnostic: [`Agent`] owns a [`ChatProvider`](crate::provider::ChatProvider), a
//! sandboxed [`Workspace`](crate::workspace::Workspace) and a budgeted
//! [`ContextManager`](crate::context::ContextManager).

pub mod escalate;
pub mod grammar;
pub mod init;
pub mod r#loop;
pub mod profile;
#[cfg(feature = "store")]
pub mod store;
pub mod stream;
pub mod tools;
pub mod verify;

pub use escalate::EscalationPolicy;
pub use init::{InitAgentsReport, parse_init_command};
pub use r#loop::{
    Agent, AgentError, AgentEvent, AgentOptions, AgentOutcome, DeepReadOutcome,
    MAX_DEEP_READ_BYTES, NoTools, RetryPolicy, SessionPolicy, ToolCall, ToolError, Toolset,
};
pub use profile::{
    AgentInput, AgentProfile, DEFAULT_AGENT_ID, ID_MAX_LEN, MAX_TOOL_ROUNDS, NAME_MAX_CHARS,
    PROMPT_MAX_CHARS,
};
pub use tools::{
    Envelope, ToolChoice, ToolPolicy, ToolSpec, builtin_tool_specs, parse_envelope, protocol_prompt,
};
pub use verify::{
    TurnMetrics, VerificationIssue, VerificationReport, VerifierPolicy, verify_outcome,
};
