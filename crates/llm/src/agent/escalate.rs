//! Model escalation policy: SLM first, stronger LLM on verification failure.
//!
//! Escalation is intentionally model-name based (`CompletionRequest.model`)
//! rather than tied to a second provider client. A `ChatProvider` that can
//! reach multiple models (the router's `WorkerChatProvider`, or an HTTP
//! provider fronted by a multi-model gateway) honors `request.model`; single-
//! model providers simply keep serving their own model unless configured.

/// Controls when an agent moves from its primary small model to stronger
/// fallback models within a single user turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EscalationPolicy {
    /// Candidate fallback model ids in priority order. Empty disables
    /// escalation entirely.
    pub targets: Vec<String>,
    /// Maximum model escalations allowed per user turn (`0` = unlimited up to
    /// distinct untried `targets`). Default 1 (SLM -> LLM once).
    pub max_escalations: usize,
    /// Tool-round budget granted to each escalated attempt (`0` falls back to
    /// `AgentOptions.max_rounds`).
    pub extra_rounds: usize,
}

impl Default for EscalationPolicy {
    fn default() -> Self {
        Self {
            targets: Vec::new(),
            max_escalations: 1,
            extra_rounds: 4,
        }
    }
}

impl EscalationPolicy {
    pub fn is_enabled(&self) -> bool {
        self.targets.iter().any(|target| !target.trim().is_empty())
    }

    /// Pick the next untried target distinct from `current_model`, or `None`
    /// when escalation is disabled or exhausted. `chain` lists models that
    /// already produced failed attempts this turn (primary model first).
    pub fn next_target(&self, current_model: &str, chain: &[String]) -> Option<String> {
        if self.max_escalations > 0 && chain.len().saturating_sub(1) >= self.max_escalations {
            return None;
        }
        self.targets
            .iter()
            .map(|target| target.trim())
            .find(|target| {
                !target.is_empty()
                    && *target != current_model
                    && !chain.iter().any(|visited| visited == *target)
            })
            .map(str::to_owned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_targets_disable_escalation() {
        let policy = EscalationPolicy::default();
        assert!(!policy.is_enabled());
        assert_eq!(policy.next_target("slm", &["slm".into()]), None);
    }

    #[test]
    fn picks_untried_distinct_target_once_by_default() {
        let policy = EscalationPolicy {
            targets: vec!["slm".into(), "llm-big".into()],
            ..EscalationPolicy::default()
        };
        assert_eq!(
            policy.next_target("slm", &["slm".into()]),
            Some("llm-big".to_owned())
        );
        assert_eq!(
            policy.next_target("llm-big", &["slm".into(), "llm-big".into()]),
            None
        );
    }

    #[test]
    fn zero_max_escalations_walks_all_distinct_targets() {
        let policy = EscalationPolicy {
            targets: vec!["llm-a".into(), "llm-b".into()],
            max_escalations: 0,
            extra_rounds: 4,
        };
        let chain = vec!["slm".to_owned()];
        assert_eq!(policy.next_target("slm", &chain), Some("llm-a".into()));
        let chain = vec!["slm".to_owned(), "llm-a".to_owned()];
        assert_eq!(policy.next_target("llm-a", &chain), Some("llm-b".into()));
    }
}
