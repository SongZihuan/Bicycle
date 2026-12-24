//! Deterministic output verification for small-model turns.
//!
//! Small models (1.5B-7B) fail in predictable, cheap-to-detect ways: empty or
//! broken-JSON answers after repair budget, repeated identical tool calls that
//! make no progress, persistent tool execution errors, and placeholder
//! summaries once tool rounds run out. This verifier catches those signals
//! without spending an extra model call, so an embedder (router cascade or
//! standalone loop) can escalate to a stronger LLM with a precise handoff.

use std::collections::HashMap;

use serde_json::Value;

use super::r#loop::AgentOutcome;

/// Placeholder prefix emitted by `Agent` when tool rounds are exhausted and
/// the summary pass still fails to produce a usable final envelope.
pub const PLACEHOLDER_SUMMARY_PREFIX: &str = "已执行上述工具操作并记录了结果";

/// Thresholds for [`verify_outcome`]. `enabled = false` turns verification
/// off (every outcome passes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifierPolicy {
    pub enabled: bool,
    /// Reject when the answer text is empty (and not a tool hand-off).
    pub reject_empty_final: bool,
    /// Reject when a malformed envelope survived the repair budget.
    pub reject_broken_envelope: bool,
    /// Reject once failed tool executions in one attempt reach this count
    /// (`0` disables the check).
    pub max_tool_failures: usize,
    /// Reject when the exact same tool with identical arguments is invoked
    /// more than this many times in one attempt (`0` disables the check).
    pub max_identical_calls: usize,
    /// Reject the generic placeholder text produced after exhausting rounds.
    pub reject_placeholder_summary: bool,
}

impl Default for VerifierPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            reject_empty_final: true,
            reject_broken_envelope: true,
            max_tool_failures: 4,
            max_identical_calls: 2,
            reject_placeholder_summary: true,
        }
    }
}

/// Observable facts collected while one model attempt runs. Counters are
/// reset for each attempt (SLM attempt vs. escalated LLM attempt) so the
/// SLM's early mistakes do not unfairly fail the stronger model.
#[derive(Debug, Clone, Default)]
pub struct TurnMetrics {
    pub tool_calls: usize,
    pub tool_failures: usize,
    pub last_tool_failed: bool,
    /// Highest invocation count seen for any single `(name, arguments)` pair.
    pub max_identical_calls: usize,
    pub repairs_used: usize,
    pub rounds_exhausted: bool,
    pub broken_envelope_returned: bool,
    pub placeholder_summary: bool,
    call_counts: HashMap<String, usize>,
    last_repeated_name: String,
}

impl TurnMetrics {
    /// Record one executed tool call and its success flag.
    pub fn record_tool(&mut self, name: &str, arguments: &Value, ok: bool) {
        self.tool_calls += 1;
        if !ok {
            self.tool_failures += 1;
            self.last_tool_failed = true;
        } else {
            self.last_tool_failed = false;
        }
        let key = format!(
            "{name}\u{1f}{}",
            serde_json::to_string(arguments).unwrap_or_default()
        );
        let count = self.call_counts.entry(key).or_insert(0);
        *count += 1;
        if *count > self.max_identical_calls {
            self.max_identical_calls = *count;
            self.last_repeated_name = name.to_owned();
        }
    }

    /// Tool name most recently associated with an identical-call repeat.
    pub fn repeated_tool_name(&self) -> &str {
        &self.last_repeated_name
    }
}

/// One failed verification rule with a human-readable reason used both for
/// telemetry and the escalation handoff prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationIssue {
    pub code: &'static str,
    pub detail: String,
}

/// Result of checking one attempt's outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationReport {
    pub passed: bool,
    pub issues: Vec<VerificationIssue>,
}

impl VerificationReport {
    /// Joined failure reasons (Chinese, model-facing).
    pub fn summary(&self) -> String {
        self.issues
            .iter()
            .map(|issue| issue.detail.as_str())
            .collect::<Vec<_>>()
            .join("；")
    }
}

/// Deterministically check one model attempt's outcome against the metrics
/// recorded during that attempt. `plain_chat` skips envelope-specific checks
/// for plain-text conversations.
pub fn verify_outcome(
    policy: &VerifierPolicy,
    outcome: &AgentOutcome,
    metrics: &TurnMetrics,
    plain_chat: bool,
) -> VerificationReport {
    if !policy.enabled || outcome.tool_calls.is_some() {
        return VerificationReport {
            passed: true,
            issues: Vec::new(),
        };
    }
    let mut issues = Vec::new();
    let trimmed = outcome.text.trim();

    if policy.reject_empty_final && trimmed.is_empty() {
        issues.push(VerificationIssue {
            code: "empty_final",
            detail: "回答为空，没有产出可用的最终文本".to_owned(),
        });
    }
    if !plain_chat {
        if policy.reject_broken_envelope && metrics.broken_envelope_returned {
            issues.push(VerificationIssue {
                code: "broken_envelope",
                detail: "多次输出不是合法的工具信封 JSON，格式修复预算已用尽".to_owned(),
            });
        }
        if policy.reject_placeholder_summary
            && (metrics.placeholder_summary
                || trimmed.starts_with(PLACEHOLDER_SUMMARY_PREFIX))
        {
            issues.push(VerificationIssue {
                code: "placeholder_summary",
                detail: "工具调用轮数已耗尽，仅得到兜底占位回复而非实质答案".to_owned(),
            });
        }
        if policy.max_tool_failures > 0 && metrics.tool_failures >= policy.max_tool_failures {
            issues.push(VerificationIssue {
                code: "tool_failures",
                detail: format!(
                    "工具执行累计失败 {} 次（最近一次失败：{}），小模型未能修正工具参数或路径",
                    metrics.tool_failures,
                    if metrics.last_tool_failed { "是" } else { "否" }
                ),
            });
        }
        if policy.max_identical_calls > 0
            && metrics.max_identical_calls > policy.max_identical_calls
        {
            issues.push(VerificationIssue {
                code: "repeated_tool_calls",
                detail: format!(
                    "相同工具与参数组合被重复调用 {} 次（如 {}），陷入无进展循环",
                    metrics.max_identical_calls,
                    metrics.repeated_tool_name()
                ),
            });
        }
    }

    VerificationReport {
        passed: issues.is_empty(),
        issues,
    }
}

/// Build the ephemeral handoff note appended to context before the stronger
/// LLM takes over. The existing tool outputs and evidence observations remain
/// in context; the note tells the LLM what went wrong and where to look.
pub fn handoff_prompt(
    user_input: &str,
    from_model: &str,
    report: &VerificationReport,
    metrics: &TurnMetrics,
) -> String {
    let mut input_preview: String = user_input.trim().chars().take(600).collect();
    if user_input.trim().chars().count() > 600 {
        input_preview.push('…');
    }
    format!(
        "【模型升级交接】小模型 {from_model} 尝试回答上述用户问题，但未通过结果验证：\n\
         - 失败原因：{reasons}\n\
         - 执行概况：共 {rounds_tool} 次工具调用（失败 {failures} 次），格式修复 {repairs} 次。\n\
         请基于上文已经收集到的工具结果与证据仓库（obs-N 可用 read_observation 按需查阅，避免盲目重复同样的失败调用）接手处理。\
         先用必要的工具核实关键事实，再给出准确、完整、直接回答用户问题的最终答案。用户原始请求：「{input}」",
        reasons = report.summary(),
        rounds_tool = metrics.tool_calls,
        failures = metrics.tool_failures,
        repairs = metrics.repairs_used,
        input = input_preview,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::FinishReason;
    use serde_json::json;

    fn outcome(text: &str) -> AgentOutcome {
        AgentOutcome {
            text: text.to_owned(),
            tool_calls: None,
            usage: Default::default(),
            finish: FinishReason::Stop,
            rounds: 1,
        }
    }

    #[test]
    fn clean_answer_passes_by_default() {
        let report = verify_outcome(
            &VerifierPolicy::default(),
            &outcome("年假一共 5 天。"),
            &TurnMetrics::default(),
            false,
        );
        assert!(report.passed);
    }

    #[test]
    fn detects_empty_broken_and_placeholder_outputs() {
        let policy = VerifierPolicy::default();
        assert_eq!(
            verify_outcome(&policy, &outcome("  "), &TurnMetrics::default(), false).issues[0].code,
            "empty_final"
        );

        let broken_metrics = TurnMetrics {
            broken_envelope_returned: true,
            ..TurnMetrics::default()
        };
        assert_eq!(
            verify_outcome(&policy, &outcome("{bad json"), &broken_metrics, false).issues[0].code,
            "broken_envelope"
        );

        let placeholder = format!("{PLACEHOLDER_SUMMARY_PREFIX}。");
        assert!(
            !verify_outcome(&policy, &outcome(&placeholder), &TurnMetrics::default(), false)
                .passed
        );
    }

    #[test]
    fn detects_persistent_tool_errors_and_identical_call_loops() {
        let policy = VerifierPolicy::default();
        let mut metrics = TurnMetrics::default();
        for _ in 0..3 {
            metrics.record_tool("read_file", &json!({"path": "a.txt"}), false);
        }
        // Three identical calls exceed max_identical_calls = 2, even though
        // tool_failures (3) is still below max_tool_failures (4).
        let report = verify_outcome(&policy, &outcome("没读到文件"), &metrics, false);
        assert!(!report.passed);
        assert!(report.issues.iter().any(|i| i.code == "repeated_tool_calls"));

        for i in 0..2 {
            metrics.record_tool("search_file", &json!({"path": "b.txt", "query": format!("q{i}")}), false);
        }
        let report = verify_outcome(&policy, &outcome("查不到"), &metrics, false);
        assert!(report.issues.iter().any(|i| i.code == "tool_failures"));
    }

    #[test]
    fn handoff_lists_failures_and_keeps_input() {
        let policy = VerifierPolicy::default();
        let report = verify_outcome(&policy, &outcome(""), &TurnMetrics::default(), false);
        let prompt = handoff_prompt("总结 readme.md", "slm-1.5b", &report, &TurnMetrics::default());
        assert!(prompt.contains("slm-1.5b"));
        assert!(prompt.contains("回答为空"));
        assert!(prompt.contains("总结 readme.md"));
    }
}
