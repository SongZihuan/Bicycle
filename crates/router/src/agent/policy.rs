//! Allow/deny policy for router-side tool execution.

use crate::config::AgentConfig;

/// Which tools router-side execution may run.
///
/// Owned so it can be snapshotted into [`crate::agent::AgentOptions`] without
/// borrowing router config across the loop.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolPolicy {
    /// Empty means every tool not in `denied` is allowed.
    pub allowed: Vec<String>,
    /// Always refused, even when listed in `allowed`.
    pub denied: Vec<String>,
}

impl ToolPolicy {
    /// Build from explicit allow/deny lists.
    pub fn new(allowed: Vec<String>, denied: Vec<String>) -> Self {
        Self { allowed, denied }
    }

    /// Whether router-side execution may run `tool`. Deny always wins.
    pub fn permits(&self, tool: &str) -> bool {
        if self.denied.iter().any(|name| name == "*" || name == tool) {
            return false;
        }
        self.allowed.is_empty() || self.allowed.iter().any(|name| name == "*" || name == tool)
    }
}

impl From<&AgentConfig> for ToolPolicy {
    fn from(config: &AgentConfig) -> Self {
        Self::new(config.allowed_tools.clone(), config.denied_tools.clone())
    }
}
