//! Standalone LLM/agent core for Bicycle.
//!
//! The crate is both a library and a binary:
//!
//! - the library is the `llm-core` boundary the router embeds: provider
//!   clients, context engineering, a sandboxed workspace and the tool loop;
//! - the `bicycle-llm` binary starts the same core independently.
//!
//! The agent talks to models only through provider APIs (OpenAI-compatible
//! `/v1/chat/completions` or Anthropic-compatible `/v1/messages`). It never
//! depends on the router's internal state, which is what makes the extraction
//! possible and keeps the standalone binary useful against any compatible
//! endpoint.

pub mod agent;
pub mod context;
pub mod mcp;
pub mod provider;
pub mod runtime;
pub mod workspace;

pub use agent::{
    Agent, AgentError, AgentEvent, AgentOptions, AgentOutcome, DeepReadOutcome, EscalationPolicy,
    NoTools, RetryPolicy, SessionPolicy, ToolCall, ToolError, ToolPolicy, Toolset, TurnMetrics,
    VerificationIssue, VerificationReport, VerifierPolicy,
};
pub use context::{ContextBudget, ContextManager, RecallHit, Segment, SegmentKind, split_text};
pub use provider::{
    ChatProvider, Completion, CompletionRequest, CompletionStream, FinishReason, HttpProvider, Message,
    ProviderConfig, ProviderError, ProviderKind, Role, StreamEvent, Usage,
};
pub use runtime::{AgentRuntime, AgentSession, RuntimeConfig, RuntimeError};
pub use workspace::{FileWindow, Workspace, WorkspaceError};
