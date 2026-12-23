//! Agent profile control plane.
//!
//! The preset model and SQLite store live in `bicycle-llm`; this module keeps
//! the router's historical paths and re-exports them for the desktop API.

pub use bicycle_llm::agent::profile::{
    AgentInput, AgentProfile, DEFAULT_AGENT_ID, ID_MAX_LEN, MAX_TOOL_ROUNDS, NAME_MAX_CHARS,
    PROMPT_MAX_CHARS,
};
pub use bicycle_llm::agent::store::{AgentError, AgentStore};
