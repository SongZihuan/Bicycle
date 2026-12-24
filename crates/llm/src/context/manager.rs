//! The working-set manager for small on-device models.
//!
//! A conversation is not replayed verbatim and history is never sliced into
//! disjoint fragments. Segments are grouped into complete user turns: static
//! pinned instructions come first (maximising KV-cache prefix reuse), followed
//! by a bounded session digest and recalled evidence, then the most recent
//! *contiguous* whole turns and the current turn. Evicted turns are indexed in
//! a lexical [`RecallIndex`] and parked observations in an [`ObservationStore`],
//! so older details remain recallable without staying in every prompt.

use std::collections::{HashSet, VecDeque};

use crate::{
    agent::tools::{Envelope, parse_envelope},
    provider::Message,
};

use super::{
    budget::{ContextBudget, estimate_tokens, truncate_to_tokens},
    observation::{ObservationStore, observation_excerpt},
    recall::{RecallHit, RecallIndex},
};

/// Default token cap for the session digest inside a prompt when not set.
fn default_summary_cap(limit: usize) -> usize {
    (limit / 4).clamp(32, 600)
}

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
    /// Logical user turn number (1-based for non-pinned turns).
    pub turn: u64,
    /// Tool that produced this segment, when `kind` is `Tool`.
    pub tool_name: Option<String>,
    /// Observation id holding the full tool output, when applicable. On
    /// tool-call `Assistant` segments it links to their paired `Tool` segment
    /// so pairs are folded atomically and never separated.
    pub obs_id: Option<String>,
    /// One-turn scaffolding (format repair prompts, malformed drafts) that is
    /// visible during retries of the current turn only and never archived.
    pub ephemeral: bool,
}

/// Result of fitting the working set into the budget.
#[derive(Debug, Clone, Default)]
pub struct PreparedContext {
    /// Messages ready for a provider request, in conversation order.
    pub messages: Vec<Message>,
    /// Older segments removed from the working set; already indexed for
    /// recall and returned so the caller can fold them into the digest.
    pub evicted: Vec<Segment>,
    /// Full text of the latest user segment when it had to be truncated.
    pub overflow: Option<Segment>,
}

/// Budgeted conversation working set plus off-context recall structures.
#[derive(Debug)]
pub struct ContextManager {
    budget: ContextBudget,
    segments: VecDeque<Segment>,
    summary: Option<String>,
    summary_token_cap: Option<usize>,
    turn_recall: Option<String>,
    evidence_index_entries: usize,
    observations: ObservationStore,
    recall_index: RecallIndex,
    current_turn: u64,
    last_prompt_tokens: usize,
    next_id: u64,
}

impl ContextManager {
    pub fn new(budget: ContextBudget) -> Self {
        Self {
            budget,
            segments: VecDeque::new(),
            summary: None,
            summary_token_cap: None,
            turn_recall: None,
            evidence_index_entries: 12,
            observations: ObservationStore::default(),
            recall_index: RecallIndex::default(),
            current_turn: 0,
            last_prompt_tokens: 0,
            next_id: 0,
        }
    }

    pub fn budget(&self) -> ContextBudget {
        self.budget
    }

    pub fn set_budget(&mut self, budget: ContextBudget) {
        self.budget = budget;
    }

    /// Override the token cap of the session digest in prompts.
    pub fn set_summary_token_cap(&mut self, cap: usize) {
        self.summary_token_cap = (cap > 0).then_some(cap);
    }

    /// Number of recent observations listed in the prompt's evidence directory
    /// (`0` disables the directory).
    pub fn set_evidence_index_entries(&mut self, entries: usize) {
        self.evidence_index_entries = entries.min(32);
    }

    pub fn observations(&self) -> &ObservationStore {
        &self.observations
    }

    pub fn observation(&self, id: &str) -> Option<&str> {
        self.observations.get(id)
    }

    /// Park text outside the context and return its observation id. Also
    /// indexes the full text for automatic recall (until FIFO-evicted).
    pub fn store_observation(&mut self, text: impl Into<String>) -> String {
        self.store_observation_from(text, "context")
    }

    pub fn store_observation_from(&mut self, text: impl Into<String>, source: &str) -> String {
        let text = text.into();
        let id = self.observations.put_with_source(text.clone(), source);
        self.recall_index.put(&id, format!("{source} 记录"), text);
        id
    }

    pub fn segments(&self) -> impl Iterator<Item = &Segment> {
        self.segments.iter()
    }

    pub fn summary(&self) -> Option<&str> {
        self.summary.as_deref()
    }

    /// Current logical user turn number (0 before the first turn).
    pub fn current_turn(&self) -> u64 {
        self.current_turn
    }

    /// Estimated prompt tokens of the most recent [`prepare`](Self::prepare).
    pub fn last_prompt_tokens(&self) -> usize {
        self.last_prompt_tokens
    }

    /// Sum of non-pinned segment tokens plus the session digest.
    pub fn working_set_tokens(&self) -> usize {
        let history: usize = self
            .segments
            .iter()
            .filter(|segment| !segment.pinned)
            .map(|segment| segment.tokens)
            .sum();
        history + self.summary.as_deref().map(estimate_tokens).unwrap_or(0)
    }

    /// Start a new logical user turn. Non-pinned segments appended afterwards
    /// belong to this turn until the next call.
    pub fn begin_turn(&mut self) -> u64 {
        self.current_turn += 1;
        self.current_turn
    }

    /// Reset non-pinned conversation memory back to an empty session while
    /// keeping pinned system instructions. Used when rehydrating a persisted
    /// session from its durable store after external edits or a restart.
    pub fn reset_history(&mut self) {
        self.segments.retain(|segment| segment.pinned);
        self.summary = None;
        self.turn_recall = None;
        self.recall_index = RecallIndex::default();
        self.observations = ObservationStore::default();
        self.current_turn = 0;
        self.last_prompt_tokens = 0;
    }

    /// Set or clear the transient recall block injected in the next request.
    /// It is not stored as a replayable segment, so it never pollutes future
    /// turns or feeds back into recall itself.
    pub fn set_turn_recall(&mut self, recall: Option<String>) {
        self.turn_recall = recall.filter(|text| !text.trim().is_empty());
    }

    /// Append a normal segment and return its id.
    pub fn push(&mut self, kind: SegmentKind, text: impl Into<String>) -> u64 {
        self.push_segment(kind, text, false, None, None, false)
    }

    /// Append a segment that participates in `prepare` (so immediate retries
    /// see it) but is discarded by [`purge_ephemeral`](Self::purge_ephemeral)
    /// without entering history, digests or the recall index.
    pub fn push_ephemeral(&mut self, kind: SegmentKind, text: impl Into<String>) -> u64 {
        self.push_segment(kind, text, false, None, None, true)
    }

    /// Remove all ephemeral scaffolding segments; returns how many were removed.
    pub fn purge_ephemeral(&mut self) -> usize {
        let before = self.segments.len();
        self.segments.retain(|segment| !segment.ephemeral);
        before - self.segments.len()
    }

    fn push_segment(
        &mut self,
        kind: SegmentKind,
        text: impl Into<String>,
        pinned: bool,
        tool_name: Option<String>,
        obs_id: Option<String>,
        ephemeral: bool,
    ) -> u64 {
        let text = text.into();
        let id = self.next_id;
        self.next_id += 1;
        let turn = if pinned {
            0
        } else if self.current_turn == 0 {
            self.current_turn = 1;
            1
        } else {
            self.current_turn
        };
        self.segments.push_back(Segment {
            id,
            kind,
            tokens: estimate_tokens(&text),
            text,
            pinned,
            turn,
            tool_name,
            obs_id,
            ephemeral,
        });
        id
    }

    /// Append a segment that is always kept (system prompt, goal).
    pub fn push_pinned(&mut self, kind: SegmentKind, text: impl Into<String>) -> u64 {
        self.push_segment(kind, text, true, None, None, false)
    }

    /// Replace the pinned system segment in place (or append one if absent).
    /// Used when workspace rules change mid-session (for example `/init`).
    pub fn replace_pinned_system(&mut self, text: impl Into<String>) {
        let text = text.into();
        if let Some(segment) = self
            .segments
            .iter_mut()
            .find(|s| s.pinned && s.kind == SegmentKind::System)
        {
            segment.tokens = estimate_tokens(&text);
            segment.text = text;
            return;
        }
        if !text.trim().is_empty() {
            self.push_pinned(SegmentKind::System, text);
        }
    }

    pub fn set_summary(&mut self, summary: impl Into<String>) {
        let summary = summary.into();
        self.summary = (!summary.trim().is_empty()).then_some(summary);
    }

    /// Store a full tool output out of context and append only a preview.
    /// Returns `(observation_id, preview)`.
    pub fn record_tool_output(
        &mut self,
        tool: &str,
        output: impl Into<String>,
    ) -> (String, String) {
        let default_tokens = (self.budget.prompt_tokens() / 10).clamp(64, 256);
        self.record_tool_output_with(tool, output, default_tokens)
    }

    /// Like [`record_tool_output`](Self::record_tool_output) with an explicit
    /// preview budget (still clamped to a safe fraction of the prompt budget).
    pub fn record_tool_output_with(
        &mut self,
        tool: &str,
        output: impl Into<String>,
        preview_tokens: usize,
    ) -> (String, String) {
        let full = output.into();
        let id = self.observations.put_with_source(full.clone(), tool);
        self.recall_index
            .put(&id, format!("{tool} 输出"), full.clone());
        let cap = preview_tokens
            .min((self.budget.prompt_tokens() / 5).max(64))
            .max(48);
        let preview = truncate_to_tokens(&full, cap);
        let pointer = if preview.chars().count() < full.chars().count() {
            format!(
                "（预览已截断，原文编号 {id}；用 read_observation 指定 query 或 start_line 按需读取）"
            )
        } else {
            format!("（原文编号 {id}，已完整显示；检索旧记录可用 recall_context）")
        };
        // Link this result back to its tool-call assistant segment via the
        // shared observation id so they form one atomic pair (no orphan calls).
        for segment in self.segments.iter_mut().rev() {
            if segment.pinned {
                continue;
            }
            if segment.kind == SegmentKind::Assistant && segment.obs_id.is_none() {
                if matches!(
                    parse_envelope(&segment.text),
                    Some(Envelope::ToolCall { .. })
                ) {
                    segment.obs_id = Some(id.clone());
                }
                break;
            }
        }
        let text = format!("【工具结果：{tool}】\n{preview}\n{pointer}");
        self.push_segment(
            SegmentKind::Tool,
            text,
            false,
            Some(tool.to_owned()),
            Some(id.clone()),
            false,
        );
        (id, preview)
    }

    /// Explicit pull retrieval for the `recall_context` tool (wide gate: the
    /// model intentionally asked to search older history).
    pub fn recall(&self, query: &str, max_tokens: usize, max_items: usize) -> Vec<RecallHit> {
        self.recall_with(query, max_tokens, max_items, 0.0, 0.0)
    }

    /// Automatic push retrieval for new user turns (strict gate: absolute score
    /// floor plus a fraction of the best hit's score, plus stopword filtering).
    /// Small models suffer more from distractor snippets than from missing
    /// vague hints, so weak matches are dropped entirely.
    pub fn auto_recall(&self, query: &str, max_tokens: usize, max_items: usize) -> Vec<RecallHit> {
        self.recall_with(query, max_tokens, max_items, 2.2, 0.5)
    }

    fn recall_with(
        &self,
        query: &str,
        max_tokens: usize,
        max_items: usize,
        min_score: f32,
        rel_floor: f32,
    ) -> Vec<RecallHit> {
        if max_tokens == 0 || max_items == 0 {
            return Vec::new();
        }
        let active_obs: Vec<String> = self
            .segments
            .iter()
            .filter_map(|segment| segment.obs_id.clone())
            .collect();
        // Over-fetch so candidates whose observation body has since been
        // FIFO-evicted or is already visible can be skipped.
        let candidates = self.recall_index.query_thresholded(
            query,
            max_tokens.saturating_mul(2),
            max_items.saturating_mul(3),
            &active_obs,
            min_score,
            rel_floor,
        );
        let mut out = Vec::new();
        let mut used = 0usize;
        for hit in candidates {
            if out.len() >= max_items || used >= max_tokens {
                break;
            }
            if hit.key.starts_with("obs-") && self.observations.get(&hit.key).is_none() {
                continue;
            }
            if used + hit.tokens > max_tokens && !out.is_empty() {
                continue;
            }
            used += hit.tokens;
            out.push(hit);
        }
        out
    }

    /// Atomically fold completed tool pairs from turns older than `keep_turn`
    /// into compact evidence cards, never touching the `role: assistant` text
    /// of surviving messages (no prose fake-assistant examples).
    ///
    /// Each pair is an assistant tool-call JSON segment linked via `obs_id` to
    /// its `Tool` result segment. Both are replaced at the call's position by a
    /// single `Tool` evidence card carrying tool name, compact arguments, key
    /// content lines and the `obs` id. Returns the number of pairs folded.
    pub fn fold_tool_pairs_before(&mut self, keep_turn: u64, card_tokens: usize) -> usize {
        self.fold_pairs_matching(&|segment| segment.turn < keep_turn, card_tokens)
    }

    /// Fold all but the newest `keep_recent` tool pairs of the *current* turn
    /// into evidence cards (used only when mid-turn pressure is high; the most
    /// recent tool evidence always stays verbatim).
    pub fn fold_current_turn_tool_pairs(
        &mut self,
        keep_recent: usize,
        card_tokens: usize,
    ) -> usize {
        let current = self.current_turn;
        let tool_ids: Vec<u64> = self
            .segments
            .iter()
            .filter(|s| !s.pinned && s.turn == current && s.kind == SegmentKind::Tool)
            .map(|s| s.id)
            .collect();
        if tool_ids.len() <= keep_recent {
            return 0;
        }
        let cutoff: HashSet<u64> = tool_ids[..tool_ids.len() - keep_recent]
            .iter()
            .copied()
            .collect();
        self.fold_pairs_matching(&|segment| cutoff.contains(&segment.id), card_tokens)
    }

    fn fold_pairs_matching(
        &mut self,
        should_fold: &dyn Fn(&Segment) -> bool,
        card_tokens: usize,
    ) -> usize {
        // Map obs_id -> assistant tool-call segment index for linked pairs.
        let mut linked_calls: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for (idx, segment) in self.segments.iter().enumerate() {
            if segment.kind == SegmentKind::Assistant
                && !segment.pinned
                && let Some(id) = &segment.obs_id
                && matches!(
                    parse_envelope(&segment.text),
                    Some(Envelope::ToolCall { .. })
                )
            {
                linked_calls.insert(id.clone(), idx);
            }
        }

        // Gather pairs to fold: (assistant_idx, tool_idx, card_segment).
        let mut pairs: Vec<(usize, usize, Segment)> = Vec::new();
        for (idx, segment) in self.segments.iter().enumerate() {
            if segment.pinned || segment.kind != SegmentKind::Tool || !should_fold(segment) {
                continue;
            }
            let Some(obs_id) = segment.obs_id.as_deref() else {
                continue;
            };
            let Some(&call_idx) = linked_calls.get(obs_id) else {
                // Already folded (or unlinked legacy segment): never re-fold.
                continue;
            };
            let call_seg = &self.segments[call_idx];
            let tool = segment.tool_name.as_deref().unwrap_or("tool");
            let args = match parse_envelope(&call_seg.text) {
                Some(Envelope::ToolCall { arguments, .. }) => compact_arguments(&arguments),
                _ => String::new(),
            };
            let full = self.observation(obs_id).unwrap_or(&segment.text);
            let gist = card_gist(full, (card_tokens * 2 / 5).max(16));
            let text = if args.is_empty() {
                format!(
                    "【已查证：{tool}】{gist}\n（原文 {obs_id}；用 read_observation(id=\"{obs_id}\", query=...) 查细节）"
                )
            } else {
                format!(
                    "【已查证：{tool}({args})】{gist}\n（原文 {obs_id}；用 read_observation(id=\"{obs_id}\", query=...) 查细节）"
                )
            };
            let card = Segment {
                id: segment.id,
                kind: SegmentKind::Tool,
                tokens: estimate_tokens(&text),
                text,
                pinned: false,
                turn: segment.turn,
                tool_name: segment.tool_name.clone(),
                obs_id: segment.obs_id.clone(),
                ephemeral: false,
            };
            pairs.push((call_idx, idx, card));
        }

        let folded = pairs.len();
        if folded == 0 {
            return 0;
        }
        // Rebuild segments: emit card at assistant position, drop both originals.
        let mut by_call: std::collections::HashMap<usize, Segment> =
            std::collections::HashMap::new();
        let mut drop_tool: HashSet<usize> = HashSet::new();
        for (call_idx, tool_idx, card) in pairs {
            by_call.insert(call_idx, card);
            drop_tool.insert(tool_idx);
        }
        let mut rebuilt = VecDeque::with_capacity(self.segments.len() - folded);
        for (idx, segment) in std::mem::take(&mut self.segments).into_iter().enumerate() {
            if let Some(card) = by_call.remove(&idx) {
                rebuilt.push_back(card);
            } else if !drop_tool.contains(&idx) {
                rebuilt.push_back(segment);
            }
        }
        self.segments = rebuilt;
        folded
    }

    /// Evict the oldest *complete* non-pinned turn groups until
    /// [`working_set_tokens`](Self::working_set_tokens) is at or below
    /// `target_tokens`. Never evicts pinned segments or the newest turn group.
    /// Returns evicted segments in original order (already recall-indexed).
    pub fn evict_oldest_turns(&mut self, target_tokens: usize) -> Vec<Segment> {
        if self.working_set_tokens() <= target_tokens {
            return Vec::new();
        }
        let groups = self.turn_groups();
        if groups.len() <= 1 {
            return Vec::new();
        }
        let mut remove_ids = HashSet::new();
        for group in &groups[..groups.len() - 1] {
            for &index in group {
                remove_ids.insert(self.segments[index].id);
            }
            if self.live_working_tokens(&remove_ids) <= target_tokens {
                break;
            }
        }
        self.remove_and_index(&remove_ids)
    }

    fn live_working_tokens(&self, extra_removed: &HashSet<u64>) -> usize {
        let history: usize = self
            .segments
            .iter()
            .filter(|segment| !segment.pinned && !extra_removed.contains(&segment.id))
            .map(|segment| segment.tokens)
            .sum();
        history + self.summary.as_deref().map(estimate_tokens).unwrap_or(0)
    }

    fn remove_and_index(&mut self, remove_ids: &HashSet<u64>) -> Vec<Segment> {
        let mut evicted = Vec::new();
        let mut kept = VecDeque::with_capacity(self.segments.len());
        while let Some(segment) = self.segments.pop_front() {
            if remove_ids.contains(&segment.id) {
                evicted.push(segment);
            } else {
                kept.push_back(segment);
            }
        }
        self.segments = kept;
        self.index_evicted(&evicted);
        evicted
    }

    fn index_evicted(&mut self, evicted: &[Segment]) {
        for segment in evicted {
            if segment.pinned || segment.ephemeral {
                continue;
            }
            let kind_label = match segment.kind {
                SegmentKind::User => "用户提问",
                SegmentKind::Assistant => "助手回复",
                SegmentKind::Tool => segment.tool_name.as_deref().unwrap_or("工具结果"),
                SegmentKind::Goal => "目标",
                SegmentKind::Summary => "摘要",
                SegmentKind::System => "说明",
            };
            self.recall_index.put(
                format!("seg-{}", segment.id),
                format!("第 {} 轮 {kind_label}", segment.turn),
                segment.text.clone(),
            );
        }
    }

    /// Partition non-pinned segment indices into contiguous turn groups.
    /// A new group starts at a `User` segment once the current group already
    /// contains an assistant response.
    fn turn_groups(&self) -> Vec<Vec<usize>> {
        let mut groups: Vec<Vec<usize>> = Vec::new();
        for (index, segment) in self.segments.iter().enumerate() {
            if segment.pinned {
                continue;
            }
            let starts_new = match groups.last() {
                None => true,
                Some(current) => {
                    segment.kind == SegmentKind::User
                        && current
                            .iter()
                            .any(|&i| self.segments[i].kind == SegmentKind::Assistant)
                }
            };
            if starts_new {
                groups.push(vec![index]);
            } else if let Some(last) = groups.last_mut() {
                last.push(index);
            }
        }
        groups
    }

    fn summary_cap(&self, limit: usize) -> usize {
        self.summary_token_cap
            .unwrap_or_else(|| default_summary_cap(limit))
    }

    /// Compute which segment ids are kept in the working set without mutating
    /// anything. Returns `(selected_ids, anchor_id, pinned_prompt_caps)`.
    fn plan_selection(
        &self,
        context_block_cost: usize,
    ) -> (HashSet<u64>, Option<u64>, Vec<(u64, usize)>) {
        let limit = self.budget.prompt_tokens();
        let mut used = context_block_cost;
        let mut selected = HashSet::new();
        let mut pinned_caps: Vec<(u64, usize)> = Vec::new();

        let pinned: Vec<&Segment> = self.segments.iter().filter(|s| s.pinned).collect();
        for (position, segment) in pinned.iter().enumerate() {
            let remaining = limit.saturating_sub(used);
            let count_left = pinned.len().saturating_sub(position).max(1);
            let share = remaining / count_left;
            let cap_tokens = segment.tokens.min(share.saturating_sub(4));
            used = used.saturating_add(cap_tokens + 4);
            selected.insert(segment.id);
            if cap_tokens < segment.tokens {
                pinned_caps.push((segment.id, cap_tokens));
            }
        }

        // Anchor: latest non-pinned User request.
        let anchor_index = self
            .segments
            .iter()
            .enumerate()
            .rev()
            .find(|(_, s)| !s.pinned && s.kind == SegmentKind::User)
            .map(|(i, _)| i);

        let groups = self.turn_groups();
        let current_group = anchor_index
            .and_then(|anchor_idx| groups.iter().position(|group| group.contains(&anchor_idx)))
            .or_else(|| groups.len().checked_sub(1));

        if let Some(anchor_idx) = anchor_index {
            let anchor = &self.segments[anchor_idx];
            let remaining = limit.saturating_sub(used);
            let anchor_cap = anchor.tokens.min(remaining.saturating_sub(4));
            used = used.saturating_add(anchor_cap + 4);
            selected.insert(anchor.id);
        }

        // Linked tool pairs (assistant tool-call + tool result) move together
        // even inside the current group so selection never creates half-pairs.
        let mut partner: std::collections::HashMap<u64, u64> = std::collections::HashMap::new();
        let mut by_obs: std::collections::HashMap<&str, Vec<u64>> =
            std::collections::HashMap::new();
        for segment in self.segments.iter().filter(|s| !s.pinned) {
            if let Some(id) = segment.obs_id.as_deref()
                && matches!(segment.kind, SegmentKind::Assistant | SegmentKind::Tool)
            {
                by_obs.entry(id).or_default().push(segment.id);
            }
        }
        for ids in by_obs.values() {
            if ids.len() == 2 {
                partner.insert(ids[0], ids[1]);
                partner.insert(ids[1], ids[0]);
            }
        }

        // Remaining members of the current (in-progress) turn group are kept
        // newest-first so ongoing tool evidence survives ahead of old chat.
        if let Some(group) = current_group.and_then(|g| groups.get(g)) {
            for &idx in group.iter().rev() {
                let segment = &self.segments[idx];
                if selected.contains(&segment.id) {
                    continue;
                }
                let other = partner
                    .get(&segment.id)
                    .and_then(|id| self.segments.iter().find(|s| s.id == *id));
                let other_cost = other
                    .filter(|o| !selected.contains(&o.id))
                    .map(|o| o.tokens + 4)
                    .unwrap_or(0);
                let cost = segment.tokens + 4 + other_cost;
                if used + cost <= limit {
                    used += cost;
                    selected.insert(segment.id);
                    if let Some(other) = other {
                        selected.insert(other.id);
                    }
                }
            }
        }

        // Prior turn groups: contiguous suffix only, never disjoint fragments.
        if let Some(current_group) = current_group {
            for group in groups[..current_group].iter().rev() {
                let group_cost: usize =
                    group.iter().map(|&idx| self.segments[idx].tokens + 4).sum();
                if used + group_cost <= limit {
                    for &idx in group {
                        selected.insert(self.segments[idx].id);
                    }
                    used += group_cost;
                } else {
                    break;
                }
            }
        }

        let anchor_id = anchor_index.map(|idx| self.segments[idx].id);
        (selected, anchor_id, pinned_caps)
    }

    /// Compact rolling directory of retained raw evidence so the small model
    /// knows which `obs-N` originals exist and can pull exact lines on demand
    /// instead of hallucinating from a summary.
    fn evidence_block(&self, limit: usize) -> String {
        let budget = (limit / 20).clamp(48, 200);
        let mut lines: Vec<String> = self
            .observations
            .iter()
            .rev()
            .take(self.evidence_index_entries)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|obs| {
                let hint = obs
                    .text
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .unwrap_or("");
                let hint = truncate_to_tokens(strip_line_no_prefix(hint), 14);
                format!("- {} {}：{}", obs.id, obs.source, hint)
            })
            .collect();
        while lines.len() > 1 {
            let joined = format!(
                "【可查证原文目录】（查细节用 read_observation 按 id 读取）\n{}",
                lines.join("\n")
            );
            if estimate_tokens(&joined) <= budget {
                break;
            }
            lines.remove(0);
        }
        if lines.is_empty() {
            String::new()
        } else {
            format!(
                "【可查证原文目录】（查细节用 read_observation 按 id 读取）\n{}",
                lines.join("\n")
            )
        }
    }

    fn context_block(&self, limit: usize) -> String {
        let mut block = String::new();
        if let Some(summary) = &self.summary {
            let text = truncate_to_tokens(summary, self.summary_cap(limit));
            if !text.is_empty() {
                block.push_str("【历史摘要】\n");
                block.push_str(&text);
            }
        }
        if self.evidence_index_entries > 0 && !self.observations.is_empty() {
            let directory = self.evidence_block(limit);
            if !directory.is_empty() {
                if !block.is_empty() {
                    block.push_str("\n\n");
                }
                block.push_str(&directory);
            }
        }
        if let Some(recall) = &self.turn_recall
            && !recall.trim().is_empty()
        {
            if !block.is_empty() {
                block.push_str("\n\n");
            }
            block.push_str("【相关回忆】\n");
            block.push_str(recall.trim());
        }
        if estimate_tokens(&block) > limit / 2 {
            block = truncate_to_tokens(&block, (limit / 2).max(32));
        }
        block
    }

    /// Fit the working set into the prompt budget without destroying stored
    /// originals. System/context messages all precede user/assistant turns so
    /// strict small-model chat templates and KV-cache prefix reuse both work.
    pub fn prepare(&mut self) -> PreparedContext {
        let limit = self.budget.prompt_tokens();
        let context_block = self.context_block(limit);
        let context_cost = if context_block.is_empty() {
            0
        } else {
            estimate_tokens(&context_block) + 4
        };
        let (selected, anchor_id, pinned_caps) = self.plan_selection(context_cost);

        let mut messages = Vec::new();
        for segment in &self.segments {
            if !segment.pinned || !selected.contains(&segment.id) {
                continue;
            }
            let text = match pinned_caps.iter().find(|(id, _)| *id == segment.id) {
                Some((_, cap)) => truncate_to_tokens(&segment.text, *cap),
                None => segment.text.clone(),
            };
            messages.push(match segment.kind {
                SegmentKind::Goal => Message::system(format!("【当前目标】\n{text}")),
                _ => Message::system(text),
            });
        }
        if !context_block.is_empty() {
            messages.push(Message::system(context_block));
        }

        let mut anchor_msg_pos = None;
        for segment in &self.segments {
            if segment.pinned || !selected.contains(&segment.id) {
                continue;
            }
            if Some(segment.id) == anchor_id {
                anchor_msg_pos = Some(messages.len());
            }
            let text = segment.text.clone();
            messages.push(match segment.kind {
                SegmentKind::User => Message::user(text),
                SegmentKind::Tool => Message::user(text),
                SegmentKind::Assistant => Message::assistant(text),
                SegmentKind::Goal | SegmentKind::Summary | SegmentKind::System => {
                    Message::user(text)
                }
            });
        }

        // Truncate only the prompt copy of an oversized anchor user message;
        // the stored segment and its full observation stay intact.
        let mut overflow = None;
        if let (Some(pos), Some(anchor_id)) = (anchor_msg_pos, anchor_id)
            && let Some(anchor_seg) = self.segments.iter().find(|s| s.id == anchor_id)
        {
            let non_anchor_cost: usize = messages
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != pos)
                .map(|(_, m)| estimate_tokens(&m.content) + 4)
                .sum();
            let allowance = limit
                .saturating_sub(non_anchor_cost)
                .saturating_sub(4)
                .max(32);
            if estimate_tokens(&anchor_seg.text) > allowance {
                let original = anchor_seg.clone();
                messages[pos].content = truncate_to_tokens(&anchor_seg.text, allowance);
                overflow = Some(original);
            }
        }

        let prompt_tokens: usize = messages
            .iter()
            .map(|m| estimate_tokens(&m.content) + 4)
            .sum();
        self.last_prompt_tokens = prompt_tokens;

        let evicted_ids: HashSet<u64> = self
            .segments
            .iter()
            .filter(|s| !s.pinned && !selected.contains(&s.id))
            .map(|s| s.id)
            .collect();
        let evicted = self.remove_and_index(&evicted_ids);

        PreparedContext {
            messages,
            evicted,
            overflow,
        }
    }

    /// Text of segments the next [`prepare`](Self::prepare) would evict,
    /// without mutating the working set or cloning the observation store.
    pub fn eviction_candidates(&self) -> Vec<Segment> {
        let limit = self.budget.prompt_tokens();
        let context_block = self.context_block(limit);
        let context_cost = if context_block.is_empty() {
            0
        } else {
            estimate_tokens(&context_block) + 4
        };
        let (selected, _, _) = self.plan_selection(context_cost);
        self.segments
            .iter()
            .filter(|s| !s.pinned && !selected.contains(&s.id))
            .cloned()
            .collect()
    }

    /// Bounded, line-aware excerpt of an observation for `read_observation`.
    pub fn observation_window(
        &self,
        id: &str,
        start_line: Option<usize>,
        query: Option<&str>,
        max_tokens: usize,
    ) -> Option<String> {
        let text = self.observation(id)?;
        Some(observation_excerpt(text, start_line, query, max_tokens))
    }
}

fn compact_arguments(value: &serde_json::Value) -> String {
    let Some(obj) = value.as_object() else {
        return truncate_to_tokens(&value.to_string(), 20);
    };
    obj.iter()
        .take(4)
        .map(|(key, val)| {
            let raw = val
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| val.to_string());
            format!("{key}={}", truncate_to_tokens(&raw, 12))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn card_gist(full: &str, max_tokens: usize) -> String {
    let mut lines = Vec::new();
    for line in full.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('【') || line.starts_with('（') {
            continue;
        }
        let clean = strip_line_no_prefix(line);
        // Skip pure file-window headers like "notes.txt 第 1-80 行 / 共 300 行".
        if clean.contains(" 行 / 共 ") {
            continue;
        }
        lines.push(clean);
        if lines.len() >= 2 {
            break;
        }
    }
    truncate_to_tokens(&lines.join("；"), max_tokens)
}

fn strip_line_no_prefix(line: &str) -> &str {
    if let Some(rest) = line.strip_prefix('L')
        && let Some((num, content)) = rest.split_once(": ")
        && !num.is_empty()
        && num.chars().all(|c| c.is_ascii_digit())
    {
        return content;
    }
    line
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
        // Stored original is NOT destructively overwritten.
        assert!(context.segments().any(|s| s.text.chars().count() == 2000));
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
        // Summary sits before user turns, never mid-conversation.
        let summary_pos = prepared
            .messages
            .iter()
            .position(|m| m.content.contains("历史摘要"))
            .unwrap();
        assert!(summary_pos < prepared.messages.len() - 1);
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

    #[test]
    fn evicted_turns_are_recalled_with_relevant_snippets() {
        let mut context = manager(600);
        context.begin_turn();
        context.push(SegmentKind::User, "帮我查一下网关密钥放在哪里");
        let secret_line =
            "网关鉴权密钥存放在 vault 路径 secret/bicycle/edge 下，字段名为 token_value";
        context.push(SegmentKind::Assistant, format!("已找到：{secret_line}"));
        // Fill enough text that the next turn evicts turn 1.
        context.begin_turn();
        context.push(SegmentKind::User, "现在聊点别的：今天吃什么？".repeat(40));

        let prepared = context.prepare();
        assert!(!prepared.evicted.is_empty(), "older turn evicted");

        // Recall about the secret from turn 1 even though it is no longer visible.
        context.begin_turn();
        context.push(SegmentKind::User, "刚才那个网关密钥路径是什么");
        let hits = context.recall("网关密钥路径", 300, 3);
        assert!(!hits.is_empty(), "should recall evicted turn");
        assert!(
            hits.iter()
                .any(|hit| hit.snippet.contains("secret/bicycle/edge")),
            "snippets: {:?}",
            hits.iter().map(|h| &h.snippet).collect::<Vec<_>>()
        );
    }

    #[test]
    fn evict_oldest_turns_keeps_whole_latest_turn() {
        let mut context = manager(2048);
        for turn in 1..=4 {
            context.begin_turn();
            context.push(
                SegmentKind::User,
                format!("第 {turn} 轮问题 {}", "内容".repeat(40)),
            );
            context.push(
                SegmentKind::Assistant,
                format!("第 {turn} 轮回答 {}", "答复".repeat(40)),
            );
        }
        let evicted = context.evict_oldest_turns(150);
        assert!(!evicted.is_empty());
        // No orphan assistant without a user in the surviving turns.
        let remaining: Vec<_> = context.segments().collect();
        assert_eq!(remaining.len() % 2, 0, "pairs kept intact: {remaining:?}");
    }

    #[test]
    fn observation_window_pages_and_searches() {
        let mut context = manager(4096);
        let body: Vec<String> = (1..=100).map(|i| format!("第 {i} 行普通内容")).collect();
        let mut full = body.join("\n");
        full.push_str("\n第 101 行关键配置 timeout_ms = 9000");
        let (id, _) = context.record_tool_output("read_file", full);

        let page = context.observation_window(&id, Some(1), None, 80).unwrap();
        assert!(page.contains("L1: "));
        assert!(page.contains("start_line="), "{page}");

        let found = context
            .observation_window(&id, None, Some("timeout_ms"), 200)
            .unwrap();
        assert!(found.contains("timeout_ms = 9000"), "{found}");
    }
    #[test]
    fn tool_pairs_fold_atomically_into_cards_without_assistant_prose() {
        let mut context = manager(2048);
        context.begin_turn();
        context.push(SegmentKind::User, "读一下 notes.txt 的配置");
        context.push(
            SegmentKind::Assistant,
            r#"{"action":"tool","name":"read_file","arguments":{"path":"notes.txt","start_line":1}}"#,
        );
        let body = (1..=40)
            .map(|i| format!("L{i}: timeout_ms = {i}00"))
            .collect::<Vec<_>>()
            .join("\n");
        let (id, _) = context.record_tool_output_with("read_file", body, 120);
        context.push(SegmentKind::Assistant, "读取完成，端口配置在开头几行");

        // Linked pair before folding.
        let call = context
            .segments()
            .find(|s| s.kind == SegmentKind::Assistant && s.obs_id.is_some())
            .expect("assistant tool call linked to observation");
        assert_eq!(call.obs_id.as_deref(), Some(id.as_str()));

        let folded = context.fold_tool_pairs_before(2, 80);
        assert_eq!(folded, 1);

        // No orphan assistant tool calls, and zero prose fake-assistant text.
        let all: Vec<&Segment> = context.segments().collect();
        for segment in &all {
            assert!(!segment.text.contains("（调用工具"));
            if segment.kind == SegmentKind::Assistant
                && let Some(Envelope::ToolCall { .. }) = parse_envelope(&segment.text)
            {
                let linked = segment.obs_id.as_deref().unwrap();
                assert!(all.iter().any(|s| {
                    s.kind == SegmentKind::Tool && s.obs_id.as_deref() == Some(linked)
                }));
            }
        }
        // Only one Tool card segment replaces the two originals.
        let tool_segments: Vec<_> = all.iter().filter(|s| s.kind == SegmentKind::Tool).collect();
        assert_eq!(tool_segments.len(), 1);
        let card = tool_segments[0];
        assert!(card.text.contains("read_file("), "card: {}", card.text);
        assert!(card.text.contains("notes.txt"), "card: {}", card.text);
        assert!(card.text.contains(&id), "card: {}", card.text);
        assert!(
            card.text.contains("timeout_ms = 100"),
            "gist: {}",
            card.text
        );
    }

    #[test]
    fn selection_never_keeps_half_a_tool_pair_under_pressure() {
        let mut context = manager(360);
        context.push_pinned(SegmentKind::System, "rules");
        context.begin_turn();
        context.push(SegmentKind::User, "开始检查");
        for round in 0..3 {
            context.push(
                SegmentKind::Assistant,
                format!(r#"{{"action":"tool","name":"read_file","arguments":{{"path":"f{round}.txt"}}}}"#),
            );
            context.record_tool_output_with("read_file", format!("内容 {round} ").repeat(80), 120);
        }
        let prepared = context.prepare();
        // Any surviving assistant tool-call JSON must have its paired Tool
        // segment (same observation id) present in the same prompt.
        let mut checked = 0;
        for message in &prepared.messages {
            if message.role == crate::provider::Role::Assistant
                && let Some(Envelope::ToolCall { .. }) = parse_envelope(&message.content)
            {
                let linked = context
                    .segments()
                    .find(|s| s.text == message.content)
                    .and_then(|s| s.obs_id.clone())
                    .expect("selected tool call must still be in context");
                assert!(
                    prepared
                        .messages
                        .iter()
                        .any(|m| m.content.contains(&linked)),
                    "prompt contains orphan tool call for {linked}"
                );
                checked += 1;
            }
        }
        assert!(
            checked >= 1,
            "expected at least one verbatim tool pair in prompt"
        );
    }

    #[test]
    fn ephemeral_scaffolding_serves_retry_then_vanishes_unindexed() {
        let mut context = manager(400);
        context.begin_turn();
        context.push(SegmentKind::User, "真实问题：端口是多少？");
        context.push_ephemeral(
            SegmentKind::Assistant,
            "{\"action\":\"tool\",\"name\":\"read_",
        );
        context.push_ephemeral(SegmentKind::User, "上一条回复不是合法的工具信封，请重试。");

        let retry = context.prepare();
        assert!(
            retry
                .messages
                .iter()
                .any(|m| m.content.contains("合法的工具信封"))
        );
        assert!(
            retry
                .messages
                .iter()
                .any(|m| m.content.contains("真实问题"))
        );
        assert_eq!(
            retry.messages.last().unwrap().content,
            "上一条回复不是合法的工具信封，请重试。"
        );

        assert_eq!(context.purge_ephemeral(), 2);
        let next = context.prepare();
        assert!(
            next.messages
                .iter()
                .all(|m| !m.content.contains("合法的工具信封"))
        );
        assert!(
            context
                .recall("合法的工具信封", 200, 5)
                .iter()
                .all(|h| h.key.starts_with("obs-"))
        );

        // Even eviction before purge must not index ephemeral text.
        context.push(SegmentKind::Assistant, "正常回答");
        context.push_ephemeral(SegmentKind::Assistant, "畸形草稿 XYZZY_EPHEMERAL");
        context.begin_turn();
        context.push(SegmentKind::User, "全新的第二轮问题");
        let evicted = context.evict_oldest_turns(1);
        assert!(
            evicted.iter().any(|s| s.ephemeral),
            "ephemeral draft evicted"
        );
        assert!(context.recall("XYZZY_EPHEMERAL", 200, 5).is_empty());
    }

    #[test]
    fn evidence_directory_lists_obs_handles_and_can_be_disabled() {
        let mut context = manager(1024);
        context.record_tool_output_with(
            "read_file",
            "notes.txt 第 1-5 行\nL1: listen_port = 8080",
            80,
        );
        context.push(SegmentKind::User, "下一个问题");
        let prepared = context.prepare();
        let dir = prepared
            .messages
            .iter()
            .find(|m| m.content.contains("可查证原文目录"))
            .expect("evidence directory block present");
        assert!(dir.content.contains("obs-") && dir.content.contains("read_file"));

        context.set_evidence_index_entries(0);
        context.set_turn_recall(None);
        let prepared = context.prepare();
        assert!(
            !prepared
                .messages
                .iter()
                .any(|m| m.content.contains("可查证原文目录"))
        );
    }

    #[test]
    fn auto_recall_gates_distractors_while_pull_recall_stays_wide() {
        let mut context = manager(600);
        context.begin_turn();
        context.push(
            SegmentKind::User,
            "网关鉴权密钥存放在 vault 路径 secret/bicycle/edge 下，字段名 token_value",
        );
        context.push(
            SegmentKind::Assistant,
            "网关密钥路径已确认：secret/bicycle/edge",
        );
        context.begin_turn();
        context.push(SegmentKind::User, "散步闲聊");
        context.push(SegmentKind::Assistant, "今天公园散步天气很好，适合野餐。");
        // Turn 1 evicted (oldest of two groups).
        assert!(!context.evict_oldest_turns(10).is_empty());
        context.begin_turn();
        context.push(SegmentKind::User, "第三句无关开场白");
        context.push(SegmentKind::Assistant, "好的。");
        // Turn 2 (散步) now oldest of remaining groups -> also archived.
        assert!(!context.evict_oldest_turns(10).is_empty());

        // Pure conversational filler: nothing injected.
        assert!(context.auto_recall("好的谢谢，嗯嗯可以", 200, 3).is_empty());
        // Single generic bigram with weak BM25 score: gated out for push...
        assert!(context.auto_recall("散步", 200, 3).is_empty());
        // ...but explicit pull still finds it.
        assert!(!context.recall("散步", 200, 3).is_empty());
        // Multi-term specific query passes push gate.
        let hits = context.auto_recall("网关密钥 vault 路径", 300, 3);
        assert!(
            hits.iter()
                .any(|h| h.snippet.contains("secret/bicycle/edge")),
            "hits: {hits:?}"
        );
    }
}
