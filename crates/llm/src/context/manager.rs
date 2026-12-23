//! The working-set manager.
//!
//! A conversation is not replayed verbatim. Segments are ranked (pinned system
//! and goal, the latest request, recent turns), evicted when the prompt budget
//! is full, and their full text can be parked in [`ObservationStore`]. The
//! agent turns evictions into a compact summary, so the next turn sees
//! "summary + recent working set" instead of an ever-growing transcript.

use std::collections::VecDeque;

use crate::provider::Message;

use super::{
    budget::{ContextBudget, estimate_tokens, truncate_to_tokens},
    observation::ObservationStore,
};

/// What a segment represents in the conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentKind {
    /// Pinned instructions, including the tool protocol.
    System,
    /// Pinned statement of what the user is trying to achieve.
    Goal,
    /// A compressed account of evicted history.
    Summary,
    User,
    Assistant,
    /// A tool result, already reduced to a preview.
    Tool,
}

/// One unit of conversation text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub id: u64,
    pub kind: SegmentKind,
    pub text: String,
    pub pinned: bool,
    pub tokens: usize,
}

/// Result of fitting the working set into the budget.
#[derive(Debug, Clone, Default)]
pub struct PreparedContext {
    /// Messages ready for a provider request, in conversation order.
    pub messages: Vec<Message>,
    /// Older segments removed from the working set; the caller should
    /// summarize them into [`ContextManager::set_summary`].
    pub evicted: Vec<Segment>,
    /// Full text of the latest user segment when it had to be truncated.
    pub overflow: Option<Segment>,
}

/// Budgeted conversation working set plus its off-context observation store.
#[derive(Debug)]
pub struct ContextManager {
    budget: ContextBudget,
    segments: VecDeque<Segment>,
    summary: Option<String>,
    observations: ObservationStore,
    next_id: u64,
}

impl ContextManager {
    pub fn new(budget: ContextBudget) -> Self {
        Self {
            budget,
            segments: VecDeque::new(),
            summary: None,
            observations: ObservationStore::default(),
            next_id: 0,
        }
    }

    pub fn budget(&self) -> ContextBudget {
        self.budget
    }

    pub fn set_budget(&mut self, budget: ContextBudget) {
        self.budget = budget;
    }

    pub fn observations(&self) -> &ObservationStore {
        &self.observations
    }

    pub fn observation(&self, id: &str) -> Option<&str> {
        self.observations.get(id)
    }

    /// Park text outside the context and return its observation id.
    pub fn store_observation(&mut self, text: impl Into<String>) -> String {
        self.observations.put(text)
    }

    pub fn segments(&self) -> impl Iterator<Item = &Segment> {
        self.segments.iter()
    }

    pub fn summary(&self) -> Option<&str> {
        self.summary.as_deref()
    }

    /// Append a normal segment and return its id.
    pub fn push(&mut self, kind: SegmentKind, text: impl Into<String>) -> u64 {
        self.push_segment(kind, text, false)
    }

    /// Append a segment that is always kept (system prompt, goal).
    pub fn push_pinned(&mut self, kind: SegmentKind, text: impl Into<String>) -> u64 {
        self.push_segment(kind, text, true)
    }

    fn push_segment(&mut self, kind: SegmentKind, text: impl Into<String>, pinned: bool) -> u64 {
        let text = text.into();
        let id = self.next_id;
        self.next_id += 1;
        self.segments.push_back(Segment {
            id,
            kind,
            tokens: estimate_tokens(&text),
            text,
            pinned,
        });
        id
    }

    pub fn set_summary(&mut self, summary: impl Into<String>) {
        let summary = summary.into();
        self.summary = (!summary.trim().is_empty()).then_some(summary);
    }

    /// Store a full tool output out of context and append only a preview.
    ///
    /// Returns `(observation_id, preview)`.
    pub fn record_tool_output(
        &mut self,
        tool: &str,
        output: impl Into<String>,
    ) -> (String, String) {
        let id = self.observations.put(output);
        let full = self.observations.get(&id).unwrap_or_default();
        let preview_tokens = (self.budget.prompt_tokens() / 6).clamp(128, 1024);
        let preview = truncate_to_tokens(full, preview_tokens);
        let text = format!(
            "【工具结果：{tool}】\n{preview}\n（完整输出：{id}，可用 read_observation 工具读取）"
        );
        self.push(SegmentKind::Tool, text);
        (id, preview)
    }

    /// Fit the working set into the prompt budget.
    ///
    /// Pinned segments and the latest user segment are always represented,
    /// even if that means truncating them. Other segments are kept newest
    /// first. Evicted segments are removed and returned for summarization.
    pub fn prepare(&mut self) -> PreparedContext {
        let limit = self.budget.prompt_tokens();
        let mut used = 0usize;
        let mut selected: Vec<u64> = Vec::new();

        // The summary represents everything older than the working set. It is
        // capped to a third of the prompt so it can never crowd out the task.
        let mut summary_message = None;
        if let Some(summary) = &self.summary {
            let cap = (limit / 3).max(1);
            let text = truncate_to_tokens(summary, cap);
            if !text.is_empty() {
                used = used.saturating_add(estimate_tokens(&text) + 4);
                summary_message = Some(format!("【历史摘要】\n{text}"));
            }
        }

        // Pinned segments share the remaining space fairly: a huge system
        // prompt cannot starve the current goal.
        let pinned: Vec<usize> = self
            .segments
            .iter()
            .enumerate()
            .filter(|(_, segment)| segment.pinned)
            .map(|(index, _)| index)
            .collect();
        for (position, index) in pinned.iter().copied().enumerate() {
            let remaining = limit.saturating_sub(used);
            let count_left = pinned.len().saturating_sub(position).max(1);
            let share = remaining / count_left;
            let segment = &mut self.segments[index];
            let original = segment.clone();
            if segment.tokens + 4 > share {
                segment.text = truncate_to_tokens(&segment.text, share.saturating_sub(4));
                segment.tokens = estimate_tokens(&segment.text);
            }
            used = used.saturating_add(segment.tokens + 4);
            selected.push(segment.id);
            let _ = original;
        }

        // The latest user request is the anchor of the turn.
        let mut overflow = None;
        if let Some(index) = self.segments.iter().rposition(|segment| {
            segment.kind == SegmentKind::User && !selected.contains(&segment.id)
        }) {
            let remaining = limit.saturating_sub(used);
            let segment = &mut self.segments[index];
            if segment.tokens + 4 > remaining {
                let original = segment.clone();
                segment.text = truncate_to_tokens(&segment.text, remaining.saturating_sub(4));
                segment.tokens = estimate_tokens(&segment.text);
                overflow = Some(original);
            }
            used = used.saturating_add(segment.tokens + 4);
            selected.push(segment.id);
        }

        // Fill with the most recent remaining turns.
        for index in (0..self.segments.len()).rev() {
            let segment = &self.segments[index];
            if selected.contains(&segment.id) {
                continue;
            }
            if used.saturating_add(segment.tokens + 4) > limit {
                break;
            }
            used = used.saturating_add(segment.tokens + 4);
            selected.push(segment.id);
        }

        // Build messages in original order; the summary precedes the turns it
        // summarizes.
        let mut messages = Vec::new();
        if let Some(summary) = summary_message {
            messages.push(Message::system(summary));
        }
        for segment in &self.segments {
            if !selected.contains(&segment.id) {
                continue;
            }
            messages.push(match segment.kind {
                SegmentKind::System => Message::system(segment.text.clone()),
                SegmentKind::Goal => Message::system(format!("【当前目标】\n{}", segment.text)),
                SegmentKind::Summary => Message::system(segment.text.clone()),
                SegmentKind::User => Message::user(segment.text.clone()),
                SegmentKind::Assistant => Message::assistant(segment.text.clone()),
                SegmentKind::Tool => Message::user(segment.text.clone()),
            });
        }

        let mut evicted = Vec::new();
        let mut kept = VecDeque::with_capacity(self.segments.len());
        while let Some(segment) = self.segments.pop_front() {
            if selected.contains(&segment.id) {
                kept.push_back(segment);
            } else {
                evicted.push(segment);
            }
        }
        self.segments = kept;

        PreparedContext {
            messages,
            evicted,
            overflow,
        }
    }

    /// Text of everything the next [`prepare`](Self::prepare) would evict,
    /// without mutating the working set. Useful for a pre-flight summary.
    pub fn eviction_candidates(&self) -> Vec<Segment> {
        let mut clone = self.clone_for_budget();
        clone.prepare().evicted
    }

    fn clone_for_budget(&self) -> Self {
        Self {
            budget: self.budget,
            segments: self.segments.clone(),
            summary: self.summary.clone(),
            observations: self.observations.clone(),
            next_id: self.next_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manager(window: usize) -> ContextManager {
        ContextManager::new(ContextBudget::new(window, 64))
    }

    #[test]
    fn keeps_pinned_and_latest_and_evicts_the_middle() {
        let mut context = manager(400);
        context.push_pinned(SegmentKind::System, "system rules");
        context.push(SegmentKind::User, "old question ".repeat(100));
        context.push(SegmentKind::Assistant, "old answer ".repeat(100));
        context.push(SegmentKind::User, "new question");
        let prepared = context.prepare();
        assert!(!prepared.evicted.is_empty());
        assert_eq!(prepared.messages.first().unwrap().content, "system rules");
        assert_eq!(prepared.messages.last().unwrap().content, "new question");
        assert!(context.summary().is_none());
    }

    #[test]
    fn oversized_latest_user_is_truncated_and_reported() {
        let mut context = manager(200);
        context.push_pinned(SegmentKind::System, "rules");
        context.push(SegmentKind::User, "字".repeat(2000));
        let prepared = context.prepare();
        let overflow = prepared.overflow.expect("full input is handed back");
        assert_eq!(overflow.text.chars().count(), 2000);
        let last = prepared.messages.last().unwrap();
        assert!(last.content.chars().count() < 2000);
    }

    #[test]
    fn summary_is_included_and_capped() {
        let mut context = manager(300);
        context.set_summary("summary ".repeat(1000));
        context.push_pinned(SegmentKind::System, "rules");
        context.push(SegmentKind::User, "next");
        let prepared = context.prepare();
        let summary = prepared
            .messages
            .iter()
            .find(|message| message.content.contains("历史摘要"))
            .unwrap();
        assert!(summary.content.chars().count() < 300);
    }

    #[test]
    fn tool_output_leaves_only_a_preview_in_context() {
        let mut context = manager(500);
        let (id, preview) = context.record_tool_output("read_file", "行\n".repeat(5000));
        assert!(context.observation(&id).unwrap().chars().count() > preview.chars().count());
        assert!(context.observations().len() == 1);
        let prepared = context.prepare();
        let tool = prepared
            .messages
            .iter()
            .find(|message| message.content.contains("read_file"))
            .unwrap();
        assert!(tool.content.contains(&id));
        assert!(tool.content.chars().count() < 2000);
    }
}
