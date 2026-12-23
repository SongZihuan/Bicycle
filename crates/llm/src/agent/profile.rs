//! Provider-agnostic agent preset model.
//!
//! Persistence (SQLite, the desktop API and session binding) stays in the
//! router; this module owns the shape of a preset and the small policy helpers
//! an embedding agent needs.

use serde::{Deserialize, Serialize};

use super::tools::ToolPolicy;

/// Profile used when a session references none.
pub const DEFAULT_AGENT_ID: &str = "default";
/// Longest profile id, in bytes.
pub const ID_MAX_LEN: usize = 64;
/// Longest display name, in characters.
pub const NAME_MAX_CHARS: usize = 60;
/// Longest system prompt, in characters.
pub const PROMPT_MAX_CHARS: usize = 32_000;
/// Upper bound on the tool-round budget.
pub const MAX_TOOL_ROUNDS: usize = 16;

/// One agent preset: prompt, model preference and tool policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentProfile {
    pub id: String,
    pub name: String,
    pub description: String,
    /// Prepended to the conversation as a system message.
    pub system_prompt: String,
    /// Preferred model; the caller's request wins when it overrides this.
    pub model_id: Option<String>,
    /// Tools the profile may run; empty means every registered tool.
    pub allowed_tools: Vec<String>,
    /// Tools always refused; deny wins over allow.
    pub denied_tools: Vec<String>,
    /// Tool rounds per turn for the standalone agent; `0` = plain chat.
    pub max_tool_rounds: usize,
    pub created_at: i64,
    pub updated_at: i64,
}

impl AgentProfile {
    /// Preset used before anything is stored (or if the table is empty).
    pub fn fallback() -> Self {
        Self {
            id: DEFAULT_AGENT_ID.to_owned(),
            name: "默认助手".to_owned(),
            description: "普通对话，不执行工具".to_owned(),
            system_prompt: String::new(),
            model_id: None,
            allowed_tools: Vec::new(),
            denied_tools: Vec::new(),
            max_tool_rounds: 0,
            created_at: 0,
            updated_at: 0,
        }
    }

    /// Permission policy this profile hands to an agent loop.
    pub fn policy(&self) -> ToolPolicy {
        ToolPolicy::new(self.allowed_tools.clone(), self.denied_tools.clone())
    }

    /// Whether the profile enables tools at all.
    pub fn tools_enabled(&self) -> bool {
        self.max_tool_rounds > 0
    }
}

/// Fields accepted when creating or updating a profile.
///
/// Every field is optional: create fills the missing ones with defaults,
/// update keeps the stored value. An empty `model_id` clears it.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AgentInput {
    pub id: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub system_prompt: Option<String>,
    pub model_id: Option<String>,
    pub allowed_tools: Option<Vec<String>>,
    pub denied_tools: Option<Vec<String>>,
    pub max_tool_rounds: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_is_plain_chat_and_policy_is_shared() {
        let profile = AgentProfile::fallback();
        assert_eq!(profile.id, DEFAULT_AGENT_ID);
        assert!(!profile.tools_enabled());
        assert!(profile.policy().permits("read_file"));

        let tools = AgentProfile {
            allowed_tools: vec!["read_file".into()],
            max_tool_rounds: 2,
            ..AgentProfile::fallback()
        };
        assert!(tools.tools_enabled());
        assert!(!tools.policy().permits("write_file"));
    }
}
