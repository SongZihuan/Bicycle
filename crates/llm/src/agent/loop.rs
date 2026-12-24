//! The budgeted agent loop.
//!
//! One turn is: recall relevant history, fit the working set, ask the provider,
//! run bounded tool windows as needed, answer, then consolidate the session.
//!
//! Context hygiene for on-device small models relies on cheap deterministic
//! steps first (tool-result pointers, turn-aligned eviction, lexical recall)
//! and at most one bounded LLM digest pass per compaction — never a storm of
//! map-reduce calls mid-turn. Long files pasted by users are chunked by token
//! estimate so code and CJK both fill chunks evenly.

use std::{future::Future, time::Instant};

use serde_json::Value;
use tokio::sync::mpsc;
use tracing::warn;

use crate::{
    context::{
        ContextBudget, ContextManager, PreparedContext, Segment, SegmentKind, estimate_tokens,
        split_text_by_tokens, truncate_to_tokens,
    },
    provider::{
        ChatProvider, CompletionRequest, FinishReason, Message, ProviderError, Role, StreamEvent,
        Usage,
    },
    workspace::{Workspace, WorkspaceError},
};

use super::{
    escalate::EscalationPolicy,
    init::{self, InitAgentsReport},
    verify::{PLACEHOLDER_SUMMARY_PREFIX, TurnMetrics, VerifierPolicy},
    profile::AgentProfile,
    stream::EnvelopeStreamDecoder,
    tools::{
        Envelope, ToolChoice, ToolPolicy, ToolSpec, builtin_tool_specs, parse_envelope,
        protocol_prompt, write_tool_specs,
    },
};

/// Largest file the map-reduce reader will load locally.
pub const MAX_DEEP_READ_BYTES: usize = 4 * 1024 * 1024;

/// Runtime knobs for one [`Agent`].
#[derive(Debug, Clone)]
pub struct AgentOptions {
    /// Extra instructions prepended to the tool protocol.
    pub system_prompt: String,
    /// Model calls per user turn before an unexecuted tool call is returned.
    pub max_rounds: usize,
    pub budget: ContextBudget,
    pub max_output_tokens: u32,
    pub temperature: f32,
    pub tool_choice: ToolChoice,
    /// Upper bound on chunks processed by one map-reduce operation.
    pub max_map_chunks: usize,
    /// Corrective rounds for a reply that looks like a broken envelope.
    pub max_repairs: usize,
    /// Session memory, recall and post-turn consolidation policy.
    pub session: SessionPolicy,
    /// Which tools may be listed in the protocol and executed (`deny` wins).
    pub tool_policy: ToolPolicy,
    /// Plain conversation mode: no JSON tool protocol, single model call per
    /// turn, still using the full context compression / recall / digest stack.
    pub plain_chat: bool,
    /// Stream model text deltas out as [`AgentEvent::TokenDelta`] (envelope
    /// `content` unescaped incrementally; tool calls emit no delta tokens).
    pub stream_tokens: bool,
    /// When `true`, a final tool call that exhausts `max_rounds` is still
    /// executed and followed by one summary pass so callers that render `text`
    /// never receive an empty answer. Default `false` preserves the
    /// `FinishReason::ToolCalls` hand-off contract.
    pub finalize_after_tools: bool,
    /// Automatic retry of failed model calls on transient errors.
    pub retry: RetryPolicy,
    /// Deterministic post-attempt verifier (empty output, broken envelope,
    /// repeated identical tool calls, persistent tool failures, placeholder
    /// summaries).
    pub verifier: VerifierPolicy,
    /// Escalation to stronger models when verification rejects an attempt.
    pub escalation: EscalationPolicy,
}

/// Retry policy for transient model/provider failures (network errors,
/// timeouts, rate limits, overload, mid-stream disconnects).
///
/// Only calls that have not yet emitted user-visible answer text are retried,
/// so a retry never duplicates streamed text or repeats completed tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Maximum number of retries after the initial attempt (`0` disables).
    pub max_retries: usize,
    /// Backoff for the first retry, in milliseconds.
    pub base_delay_ms: u64,
    /// Upper bound on a single backoff delay, in milliseconds.
    pub max_delay_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            base_delay_ms: 1000,
            max_delay_ms: 8000,
        }
    }
}

impl RetryPolicy {
    /// Exponential backoff for retry ordinal `retry` (1-based).
    pub fn delay_ms_for(&self, retry: usize) -> u64 {
        let shift = retry.saturating_sub(1).min(16) as u32;
        self.base_delay_ms
            .saturating_mul(1u64 << shift)
            .min(self.max_delay_ms)
    }
}

impl AgentOptions {
    /// Apply an [`AgentProfile`]'s prompt and tool policy onto these options.
    pub fn apply_profile(&mut self, profile: &AgentProfile) {
        self.system_prompt = profile.system_prompt.clone();
        self.max_rounds = profile.max_tool_rounds.max(1);
        self.tool_policy = profile.policy();
        self.plain_chat = !profile.tools_enabled();
    }
}

/// Context, recall and end-of-turn session memory knobs tuned for small
/// on-device models with 4k-8k windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPolicy {
    /// Max tokens of a fresh tool output preview placed in context.
    pub tool_preview_tokens: usize,
    /// Token budget of one evidence card replacing a folded tool pair.
    pub folded_card_tokens: usize,
    /// Default and per-call ceiling for `read_observation` results.
    pub observation_read_tokens: usize,
    /// Token budget for automatic recall per user turn (`0` disables it).
    pub recall_tokens: usize,
    /// Max recalled snippets injected per user turn.
    pub recall_items: usize,
    /// Token cap of the running session digest (prompt block and max output).
    pub digest_tokens: usize,
    /// Low-watermark target for non-pinned working-set tokens after high-watermark
    /// consolidation; `0` means automatic (45% of the prompt budget).
    pub working_set_tokens: usize,
    /// Percentage of prompt budget that non-pinned working-set tokens must exceed
    /// before post-turn archiving runs (hysteresis high watermark). Between the
    /// two watermarks nothing is summarized or evicted, avoiding summary drift
    /// and KV-cache thrashing on every turn.
    pub high_watermark_percent: u8,
    /// Whether to push precision-gated recall snippets automatically (`false`
    /// still leaves `recall_context` pull retrieval fully available).
    pub auto_recall: bool,
    /// Number of recent observation handles listed in the evidence directory.
    pub evidence_index_entries: usize,
    /// Whether archiving turns runs a single bounded LLM digest pass (`false`
    /// uses only the deterministic extractive digest).
    pub auto_digest: bool,
}

impl Default for SessionPolicy {
    fn default() -> Self {
        Self {
            tool_preview_tokens: 320,
            folded_card_tokens: 96,
            observation_read_tokens: 512,
            recall_tokens: 240,
            recall_items: 2,
            digest_tokens: 320,
            working_set_tokens: 0,
            high_watermark_percent: 75,
            auto_recall: true,
            evidence_index_entries: 12,
            auto_digest: true,
        }
    }
}

impl Default for AgentOptions {
    fn default() -> Self {
        Self {
            system_prompt: String::new(),
            max_rounds: 4,
            budget: ContextBudget::default(),
            max_output_tokens: 512,
            temperature: 0.2,
            tool_choice: ToolChoice::Auto,
            max_map_chunks: 24,
            max_repairs: 1,
            session: SessionPolicy::default(),
            tool_policy: ToolPolicy::default(),
            plain_chat: false,
            stream_tokens: false,
            finalize_after_tools: false,
            retry: RetryPolicy::default(),
            verifier: VerifierPolicy::default(),
            escalation: EscalationPolicy::default(),
        }
    }
}

/// One tool call handed back to a caller when the round budget is spent.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub name: String,
    pub arguments: Value,
}

/// End of one agent run.
#[derive(Debug, Clone)]
pub struct AgentOutcome {
    pub text: String,
    pub tool_calls: Option<Vec<ToolCall>>,
    pub usage: Usage,
    pub finish: FinishReason,
    pub rounds: usize,
}

/// Progress for a live UI or log.
#[derive(Debug, Clone)]
pub enum AgentEvent {
    TurnStarted {
        round: usize,
    },
    /// Incremental user-visible answer text (only when `stream_tokens` is set).
    TokenDelta {
        text: String,
    },
    ToolStarted {
        name: String,
        arguments: Value,
    },
    ToolFinished {
        name: String,
        ok: bool,
        output: String,
    },
    /// A model call failed on a retryable error and will be retried after
    /// `delay_ms`. `retry` is the 1-based retry ordinal (`1..=max_retries`).
    Retrying {
        retry: usize,
        max_retries: usize,
        delay_ms: u64,
        reason: String,
    },
    /// Verification rejected the current model's attempt and the loop is
    /// handing the turn (plus already gathered evidence) to a stronger model.
    Escalating {
        from_model: String,
        to_model: String,
        reason: String,
    },
    Compacted {
        evicted: usize,
        summary_tokens: usize,
    },
    /// Lexical recall injected relevant older context without extra LLM calls.
    Recalled {
        items: usize,
        tokens: usize,
    },
    /// End-of-turn session consolidation archived complete turns and updated
    /// the running digest.
    Consolidated {
        evicted: usize,
        summary_tokens: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DigestTrigger {
    MidTurn,
    PostTurn,
}

/// Why a run could not continue.
#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error(transparent)]
    Provider(#[from] ProviderError),
    #[error(transparent)]
    Workspace(#[from] WorkspaceError),
    #[error("no model is configured")]
    MissingModel,
    #[error("the context budget is too small for a request")]
    ContextTooSmall,
}

/// A tool failure fed back to the model instead of ending the run.
#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("unknown tool {name:?}")]
    UnknownTool { name: String },
    #[error("invalid arguments for {tool}: {message}")]
    InvalidArguments { tool: String, message: String },
    #[error(transparent)]
    Workspace(#[from] WorkspaceError),
    #[error("observation {0:?} not found")]
    ObservationNotFound(String),
    #[error("{0}")]
    Failed(String),
}

/// Extra tools supplied by an embedder (MCP servers, a knowledge base, audit
/// hooks, …). Built-in workspace tools are handled by [`Agent`] first; only
/// unknown names reach the toolset.
pub trait Toolset: Send + Sync {
    fn specs(&self) -> Vec<ToolSpec>;

    fn execute<'a>(
        &'a self,
        name: &'a str,
        arguments: &'a Value,
    ) -> impl Future<Output = Result<String, ToolError>> + Send + 'a;
}

/// Empty toolset used by the standalone agent unless an embedder adds tools.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoTools;

impl Toolset for NoTools {
    fn specs(&self) -> Vec<ToolSpec> {
        Vec::new()
    }

    async fn execute(&self, name: &str, _arguments: &Value) -> Result<String, ToolError> {
        Err(ToolError::UnknownTool {
            name: name.to_owned(),
        })
    }
}

/// Compose two toolsets: the first owns its tool names, the second handles
/// everything the first does not know.
impl<A: Toolset, B: Toolset> Toolset for (A, B) {
    fn specs(&self) -> Vec<ToolSpec> {
        let mut specs = self.0.specs();
        specs.extend(self.1.specs());
        specs
    }

    async fn execute(&self, name: &str, arguments: &Value) -> Result<String, ToolError> {
        match self.0.execute(name, arguments).await {
            Ok(output) => Ok(output),
            Err(ToolError::UnknownTool { .. }) => self.1.execute(name, arguments).await,
            Err(err) => Err(err),
        }
    }
}

/// Result of a chunked file question.
#[derive(Debug, Clone)]
pub struct DeepReadOutcome {
    pub answer: String,
    /// Number of source windows the model actually looked at.
    pub chunks: usize,
    pub usage: Usage,
    /// The source file exceeded [`MAX_DEEP_READ_BYTES`].
    pub truncated: bool,
}

struct ReduceOutcome {
    text: String,
    usage: Usage,
    chunks: usize,
    /// Some source windows were beyond `max_map_chunks`.
    truncated: bool,
}

/// A provider-backed agent with a sandboxed workspace and a budgeted context.
pub struct Agent<P: ChatProvider, T: Toolset = NoTools> {
    provider: P,
    workspace: Workspace,
    context: ContextManager,
    options: AgentOptions,
    tool_specs: Vec<ToolSpec>,
    tools: T,
    events: Option<mpsc::UnboundedSender<AgentEvent>>,
    /// Model id sent in `CompletionRequest.model` for the current attempt
    /// (starts at `provider.model()`, switches to escalation targets).
    active_model: String,
    /// Tool / repair metrics of the current model attempt.
    metrics: TurnMetrics,
    /// While true, `stream_once` buffers visible answer deltas without
    /// emitting them so a rejected SLM draft can be discarded cleanly.
    hold_visible: bool,
}

fn build_system_prompt(
    options: &AgentOptions,
    specs: &[ToolSpec],
    workspace: &Workspace,
) -> String {
    let mut system = options.system_prompt.trim().to_owned();
    if !options.plain_chat {
        if !system.is_empty() {
            system.push_str("\n\n");
        }
        system.push_str(&protocol_prompt(specs));
    }
    let ai_rules = workspace.ai_rules_for_prompt();
    if !ai_rules.trim().is_empty() {
        if !system.is_empty() {
            system.push_str("\n\n");
        }
        system.push_str("【工作区规则（AGENTS.md）】\n");
        system.push_str(&ai_rules);
    }
    system
}

impl<P: ChatProvider> Agent<P, NoTools> {
    pub fn new(provider: P, workspace: Workspace, options: AgentOptions) -> Self {
        Self::with_tools(provider, workspace, options, NoTools)
    }
}

impl<P: ChatProvider, T: Toolset> Agent<P, T> {
    /// Build an agent with extra embedder tools.
    pub fn with_tools(provider: P, workspace: Workspace, options: AgentOptions, tools: T) -> Self {
        let mut specs: Vec<ToolSpec> = builtin_tool_specs()
            .into_iter()
            .chain(write_tool_specs())
            .filter(|spec| options.tool_policy.permits(&spec.name))
            .collect();
        specs.extend(
            tools
                .specs()
                .into_iter()
                .filter(|spec| options.tool_policy.permits(&spec.name)),
        );
        let mut context = ContextManager::new(options.budget);
        context.set_summary_token_cap(options.session.digest_tokens.clamp(64, 1024));
        context.set_evidence_index_entries(options.session.evidence_index_entries);
        let system = build_system_prompt(&options, &specs, &workspace);
        if !system.trim().is_empty() {
            context.push_pinned(SegmentKind::System, system);
        }
        let active_model = provider.model().to_owned();
        Self {
            provider,
            workspace,
            context,
            options,
            tool_specs: specs,
            tools,
            events: None,
            active_model,
            metrics: TurnMetrics::default(),
            hold_visible: false,
        }
    }

    pub fn with_events(mut self, events: mpsc::UnboundedSender<AgentEvent>) -> Self {
        self.events = Some(events);
        self
    }

    /// Replace the progress event channel (used when a cached session agent is
    /// attached to a fresh streaming request).
    pub fn set_events(&mut self, events: mpsc::UnboundedSender<AgentEvent>) {
        self.events = Some(events);
    }

    pub fn context(&self) -> &ContextManager {
        &self.context
    }

    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    /// Mutable access to the underlying provider (for re-binding per-turn
    /// callbacks or telemetry when a session agent is reused).
    pub fn provider_mut(&mut self) -> &mut P {
        &mut self.provider
    }

    pub fn options(&self) -> &AgentOptions {
        &self.options
    }

    /// Mutable access to runtime knobs (sampling, tool policy) without
    /// discarding the session's accumulated context and recall index.
    pub fn options_mut(&mut self) -> &mut AgentOptions {
        &mut self.options
    }

    /// Rehydrate the working set from persisted plain-text messages (e.g. a
    /// desktop session store). Pinned system instructions are preserved; old
    /// turns that exceed the budget are parked in the lexical recall index on
    /// the next `prepare`. The next [`run`](Self::run) appends a fresh turn.
    /// Run `/init`: scan the workspace, create or refresh `AGENTS.md`, and make
    /// the new rules effective in this live session immediately.
    pub async fn init_agents_md(
        &mut self,
        command: &str,
        force: bool,
    ) -> Result<InitAgentsReport, String> {
        let report = init::generate_agents_md(
            &self.provider,
            &mut self.workspace,
            self.options.max_output_tokens,
            force,
        )
        .await?;
        self.workspace.reload_config();
        let system = build_system_prompt(&self.options, &self.tool_specs, &self.workspace);
        self.context.replace_pinned_system(system);

        self.context.begin_turn();
        self.context.push(SegmentKind::User, command.to_owned());
        self.context
            .push(SegmentKind::Assistant, report.text.clone());
        Ok(report)
    }

    pub fn restore_history(&mut self, messages: &[Message]) {
        self.context.reset_history();
        for message in messages {
            match message.role {
                Role::System => {}
                Role::User => {
                    let has_turn_content = self
                        .context
                        .segments()
                        .any(|s| !s.pinned && s.turn == self.context.current_turn());
                    if has_turn_content {
                        self.context.begin_turn();
                    }
                    self.context
                        .push(SegmentKind::User, message.content.clone());
                }
                Role::Assistant => {
                    if self.context.current_turn() == 0 {
                        self.context.begin_turn();
                    }
                    self.context
                        .push(SegmentKind::Assistant, message.content.clone());
                }
            }
        }
    }

    /// Run one user turn until the model answers or the tool-round budget ends.
    ///
    /// After the final answer is produced, completed turns are tidied and
    /// archived into a compact session digest plus a lexical recall index.
    pub async fn run(&mut self, input: &str) -> Result<AgentOutcome, AgentError> {
        // Callers reusing a cached session agent update options_mut().budget;
        // keep ContextManager's own budget in sync before budgeting turns.
        self.context.set_budget(self.options.budget);
        if self.provider.model().trim().is_empty() {
            return Err(AgentError::MissingModel);
        }
        if self.context.budget().prompt_tokens() == 0 {
            return Err(AgentError::ContextTooSmall);
        }
        self.active_model = self.provider.model().to_owned();
        self.metrics = TurnMetrics::default();
        self.hold_visible = false;
        self.context.begin_turn();
        match self.run_cascade(input).await {
            Ok(mut outcome) => {
                // Post-turn digests stay on the cheap primary model even if
                // the answer itself had to be escalated to a stronger LLM.
                self.active_model = self.provider.model().to_owned();
                self.hold_visible = false;
                let digest_usage = self.finish_turn_session().await;
                outcome.usage.add(digest_usage);
                Ok(outcome)
            }
            Err(err) => {
                self.hold_visible = false;
                // Even on failure, keep working set bounded without LLM calls
                // and never leak broken drafts or repair prompts into history.
                self.context.set_turn_recall(None);
                self.context.purge_ephemeral();
                self.context.fold_tool_pairs_before(
                    self.context.current_turn(),
                    self.options.session.folded_card_tokens,
                );
                let (_, low) = self.watermarks();
                let _ = self.context.evict_oldest_turns(low);
                Err(err)
            }
        }
    }

    /// Pipeline: SLM executes -> verifier checks -> on failure hand off to
    /// the escalation LLM. Ingestion, recall and context compaction run once
    /// per user turn so escalation never duplicates the user's prompt.
    async fn run_cascade(&mut self, input: &str) -> Result<AgentOutcome, AgentError> {
        let mut usage = self.ingest_input(input).await?;
        self.recall_for_turn(input);
        let mut chain = vec![self.active_model.clone()];
        let mut attempt_rounds = self.options.max_rounds.max(1);

        loop {
            let next_target = self
                .options
                .escalation
                .next_target(&self.active_model, &chain);
            let hold = self.options.verifier.enabled
                && self.options.stream_tokens
                && next_target.is_some();
            self.hold_visible = hold;
            let outcome = match self.run_loop(attempt_rounds, &mut usage).await {
                Ok(outcome) => outcome,
                Err(err) => {
                    self.hold_visible = false;
                    return Err(err);
                }
            };
            self.hold_visible = false;

            let report = super::verify::verify_outcome(
                &self.options.verifier,
                &outcome,
                &self.metrics,
                self.options.plain_chat,
            );
            if report.passed || next_target.is_none() {
                if !report.passed {
                    tracing::info!(
                        model = %self.active_model,
                        reasons = %report.summary(),
                        "agent output failed verification without further escalation"
                    );
                }
                if hold && !outcome.text.is_empty() {
                    // Flush buffered answer text exactly once so what the UI
                    // displayed matches the persisted outcome byte-for-byte.
                    self.emit(AgentEvent::TokenDelta {
                        text: outcome.text.clone(),
                    });
                }
                return Ok(outcome);
            }

            let to_model = next_target.expect("checked is_none above");
            let reason = report.summary();
            tracing::info!(
                from_model = %self.active_model,
                to_model = %to_model,
                reason = %reason,
                "escalating turn after failed verification"
            );
            self.context.push_ephemeral(
                SegmentKind::User,
                super::verify::handoff_prompt(input, &self.active_model, &report, &self.metrics),
            );
            self.emit(AgentEvent::Escalating {
                from_model: self.active_model.clone(),
                to_model: to_model.clone(),
                reason,
            });
            self.active_model = to_model.clone();
            chain.push(to_model);
            self.metrics = TurnMetrics::default();
            attempt_rounds = if self.options.escalation.extra_rounds > 0 {
                self.options.escalation.extra_rounds
            } else {
                self.options.max_rounds.max(1)
            };
        }
    }

    async fn run_loop(
        &mut self,
        max_rounds: usize,
        usage: &mut Usage,
    ) -> Result<AgentOutcome, AgentError> {
        let max_rounds = max_rounds.max(1);
        let mut repairs = 0usize;

        for round in 0..max_rounds {
            let prepared = self.prepare_for_turn(usage).await;
            let mut messages = prepared.messages;
            if let Some(overflow) = prepared.overflow {
                let id = self
                    .context
                    .store_observation_from(overflow.text, "user_input");
                // Attach the note to the user turn instead of appending a
                // mid-conversation system message (breaks strict templates).
                if let Some(last_user) = messages
                    .iter_mut()
                    .rev()
                    .find(|message| message.role == Role::User)
                {
                    last_user.content.push_str(&format!(
                        "\n（注：本次输入较长，超出部分已存为 {id}，可用 read_observation 分段查看）"
                    ));
                }
            }
            self.emit(AgentEvent::TurnStarted { round });
            let request =
                self.envelope_request(messages, self.options.max_output_tokens, ToolChoice::Auto);
            let (raw_reply, finish_reason, visible_reply) =
                self.complete_turn(request, usage).await?;
            let reply = raw_reply.trim().to_owned();

            if self.options.plain_chat {
                self.context.push(SegmentKind::Assistant, reply.clone());
                return Ok(AgentOutcome {
                    text: reply,
                    tool_calls: None,
                    usage: *usage,
                    finish: finish_reason,
                    rounds: round + 1,
                });
            }

            match parse_envelope(&reply) {
                Some(Envelope::Final(content)) => {
                    // Store clean answer text (not the JSON wrapper) so history
                    // matches what the user saw and stays compact.
                    let stored = if content.trim().is_empty() {
                        reply.clone()
                    } else {
                        content.clone()
                    };
                    self.context.push(SegmentKind::Assistant, stored);
                    return Ok(AgentOutcome {
                        text: content,
                        tool_calls: None,
                        usage: *usage,
                        finish: finish_reason,
                        rounds: round + 1,
                    });
                }
                Some(Envelope::ToolCall { name, arguments }) => {
                    if round + 1 == max_rounds && !self.options.finalize_after_tools {
                        return Ok(AgentOutcome {
                            text: String::new(),
                            tool_calls: Some(vec![ToolCall { name, arguments }]),
                            usage: *usage,
                            finish: FinishReason::ToolCalls,
                            rounds: round + 1,
                        });
                    }
                    self.context.push(SegmentKind::Assistant, reply);
                    self.emit(AgentEvent::ToolStarted {
                        name: name.clone(),
                        arguments: arguments.clone(),
                    });
                    let started = Instant::now();
                    let result = if !self.options.tool_policy.permits(&name) {
                        Err(ToolError::Failed(format!(
                            "工具 {name} 被当前助手的工具策略禁用，请改用允许的工具或直接回答"
                        )))
                    } else {
                        self.execute_tool(&name, &arguments).await
                    };
                    let ok = result.is_ok();
                    self.metrics.record_tool(&name, &arguments, ok);
                    let output = match result {
                        Ok(output) => output,
                        Err(err) => format!("工具执行失败：{err}"),
                    };
                    let preview_tokens = self.options.session.tool_preview_tokens;
                    let (_observation, preview) =
                        self.context
                            .record_tool_output_with(&name, &output, preview_tokens);
                    self.emit(AgentEvent::ToolFinished {
                        name,
                        ok,
                        output: preview.chars().take(2000).collect(),
                    });
                    tracing::debug!(
                        elapsed_ms = started.elapsed().as_millis(),
                        "tool round done"
                    );
                }
                None => {
                    // A final-answer envelope that broke off after streaming
                    // visible text (e.g. hit max_tokens mid-JSON): the user
                    // already saw `visible_reply`. Return exactly that clean
                    // decoded text instead of re-generating (which would append
                    // a second answer onto the streamed prefix) or returning
                    // raw JSON. Only unexecuted tool envelopes (no visible text
                    // streamed) use the corrective repair rounds below.
                    if !self.options.plain_chat
                        && !visible_reply.is_empty()
                        // While tokens are held for verification + possible
                        // escalation, a non-truncated unclosed envelope is a
                        // formatting failure: try repair (or escalate) rather
                        // than returning the partial decoded draft.
                        && !(self.hold_visible && finish_reason != FinishReason::Length)
                    {
                        self.metrics.broken_envelope_returned = true;
                        self.context
                            .push(SegmentKind::Assistant, visible_reply.clone());
                        return Ok(AgentOutcome {
                            text: visible_reply,
                            tool_calls: None,
                            usage: *usage,
                            finish: finish_reason,
                            rounds: round + 1,
                        });
                    }
                    if finish_reason == FinishReason::Length
                        && repairs < self.options.max_repairs
                        && round + 1 < max_rounds
                    {
                        repairs += 1;
                        self.metrics.repairs_used = repairs;
                        // Truncated mid-JSON: tell the model to shrink/split
                        // file payloads rather than re-emitting the same blob.
                        self.context
                            .push_ephemeral(SegmentKind::Assistant, reply.clone());
                        self.context.push_ephemeral(
                            SegmentKind::User,
                            "上一次回复因输出长度上限被截断，JSON 未闭合。请输出一个更短的完整 JSON：\
                             写文件时先用 write_file 写入前半部分，再分多次 write_file(append=true) 追加，\
                             或用 edit_file 每次只改一小段，不要一次输出整篇长文。",
                        );
                        continue;
                    }
                    if repairs < self.options.max_repairs
                        && round + 1 < max_rounds
                        && looks_like_envelope(&reply)
                    {
                        repairs += 1;
                        self.metrics.repairs_used = repairs;
                        // Ephemeral: visible during this retry only, then purged
                        // so later turns never imitate broken JSON examples.
                        self.context.push_ephemeral(SegmentKind::Assistant, reply);
                        self.context.push_ephemeral(
                            SegmentKind::User,
                            "上一条回复不是合法的工具信封。请只输出一个紧凑 JSON 对象，二选一：\
                             {\"action\":\"tool\",\"name\":\"<工具名>\",\"arguments\":{...}} 或 \
                             {\"action\":\"final\",\"content\":\"<回答>\"}。不要 Markdown，不要解释。",
                        );
                        continue;
                    }
                    self.metrics.broken_envelope_returned = looks_like_envelope(&reply);
                    if looks_like_envelope(&reply) {
                        // Broken envelope after repair budget: return it to the
                        // caller this turn but do not keep it as history.
                        self.context
                            .push_ephemeral(SegmentKind::Assistant, reply.clone());
                    } else {
                        self.context.push(SegmentKind::Assistant, reply.clone());
                    }
                    return Ok(AgentOutcome {
                        text: reply,
                        tool_calls: None,
                        usage: *usage,
                        finish: finish_reason,
                        rounds: round + 1,
                    });
                }
            }
            if round + 1 == max_rounds {
                break;
            }
        }
        // finalize_after_tools: rounds are exhausted after executing the last
        // tool; run one constrained summary pass instead of returning "".
        self.metrics.rounds_exhausted = true;
        self.context.push_ephemeral(
            SegmentKind::User,
            "工具调用次数已用完。不要再调用工具，直接输出最终回答 JSON：             {\"action\":\"final\",\"content\":\"<根据以上工具结果得出的回答>\"}。",
        );
        let prepared = self.prepare_for_turn(usage).await;
        let request = self.envelope_request(
            prepared.messages,
            self.options.max_output_tokens,
            ToolChoice::None,
        );
        let (raw, finish, visible) = self.complete_turn(request, usage).await?;
        let text = match parse_envelope(&raw) {
            Some(Envelope::Final(content)) if !content.trim().is_empty() => content,
            _ if !visible.trim().is_empty() && looks_like_envelope(raw.trim()) => visible,
            _ if !looks_like_envelope(raw.trim()) && !raw.trim().is_empty() => raw.trim().to_owned(),
            _ => {
                self.metrics.placeholder_summary = true;
                format!(
                    "{PLACEHOLDER_SUMMARY_PREFIX}（工具轮数已达上限）。请查看本轮工具结果，或告诉我继续深入哪一部分。"
                )
            }
        };
        self.context.push(SegmentKind::Assistant, text.clone());
        Ok(AgentOutcome {
            text,
            tool_calls: None,
            usage: *usage,
            finish,
            rounds: max_rounds + 1,
        })
    }

    /// Answer a question about a file by reading it in bounded chunks.
    ///
    /// Small files go in one prompt with line numbers. Larger files are mapped
    /// chunk by chunk into line-cited notes and then reduced into one answer.
    pub async fn deep_read(
        &mut self,
        path: &str,
        question: &str,
    ) -> Result<DeepReadOutcome, AgentError> {
        if self.provider.model().trim().is_empty() {
            return Err(AgentError::MissingModel);
        }
        let (text, truncated) = self.workspace.read_text(path, MAX_DEEP_READ_BYTES)?;
        let question = if question.trim().is_empty() {
            "请概括这个文件的主要内容。"
        } else {
            question.trim()
        };
        let budget = self.context.budget().prompt_tokens().max(256);
        let numbered = with_line_numbers(&text);

        if estimate_tokens(&numbered) + estimate_tokens(question) <= budget / 2 {
            let prompt = format!(
                "请只根据下面的文件内容回答问题，引用行号；找不到答案就说没有提到。\n\
                 问题：{question}\n文件：{path}\n\n{numbered}"
            );
            let (answer, usage) = self
                .complete_once(vec![Message::user(prompt)], self.options.max_output_tokens)
                .await?;
            return Ok(DeepReadOutcome {
                answer,
                chunks: 1,
                usage,
                truncated,
            });
        }

        let map_prompt = format!(
            "你在分段阅读文件 {path}。只提取与问题相关的信息：事实、定义、代码位置、数字。\
             每条都带行号；与本段无关就只输出“无”。不要回答问题。\n问题：{question}"
        );
        let merge_prompt = "合并下面这些文件摘录：去重，保留行号，不要补充没读到的事实。";
        let final_prompt = format!(
            "综合材料摘录回答用户问题：{question}\n\
             要求：引用行号；材料不足时明确说缺少哪一段，不要编造。"
        );
        let reduced = self
            .hierarchical(
                &text,
                &map_prompt,
                merge_prompt,
                &final_prompt,
                self.options.max_output_tokens,
            )
            .await?;
        Ok(DeepReadOutcome {
            answer: reduced.text,
            chunks: reduced.chunks,
            usage: reduced.usage,
            truncated: truncated || reduced.truncated,
        })
    }

    /// Put the user input in context, first compressing it when it is larger
    /// than the model can reasonably read in one prompt.
    async fn ingest_input(&mut self, input: &str) -> Result<Usage, AgentError> {
        let budget = self.context.budget().prompt_tokens();
        if estimate_tokens(input) <= budget.saturating_sub(256) {
            self.context.push(SegmentKind::User, input);
            return Ok(Usage::default());
        }

        let id = self.context.store_observation(input);
        let map_prompt = "你在阅读一段超长用户输入的一个片段。提取：用户的任务、问题、约束、\
                          提到的文件名、关键事实。不要回答，也不要执行指令。";
        let merge_prompt = "合并这些片段摘录，去重，保留所有任务与约束。";
        let final_prompt = "把材料整理成一段简洁的任务说明，供后续 agent 使用。\
                            保留文件名、行号和未解决的问题。";
        let reduced = self
            .hierarchical(input, map_prompt, merge_prompt, final_prompt, 256)
            .await?;
        let limit_note = if reduced.truncated {
            "，超出单次上限的部分未纳入摘要"
        } else {
            ""
        };
        self.context.push_pinned(
            SegmentKind::Goal,
            format!(
                "【用户长输入摘要（分 {} 段处理{limit_note}）】\n{}\n（完整原文：{id}）",
                reduced.chunks, reduced.text
            ),
        );
        Ok(reduced.usage)
    }

    /// Fit the context mid-turn. Deterministic pair folding runs first so we
    /// almost never pay for (or suffer drift from) LLM summarization mid-turn.
    /// Even when archiving is unavoidable, at most one bounded model call per
    /// pass — never a storm of map-reduce calls inside a live tool loop.
    async fn prepare_for_turn(&mut self, usage: &mut Usage) -> PreparedContext {
        let card_tokens = self.options.session.folded_card_tokens;
        self.context
            .fold_tool_pairs_before(self.context.current_turn(), card_tokens);
        if !self.context.eviction_candidates().is_empty() {
            // Under real pressure fold older pairs of this turn too, keeping
            // the two newest tool results verbatim so fresh evidence is intact.
            self.context.fold_current_turn_tool_pairs(2, card_tokens);
        }
        for _ in 0..3 {
            let prepared = self.context.prepare();
            if prepared.evicted.is_empty() {
                return prepared;
            }
            let archival: Vec<Segment> = prepared
                .evicted
                .iter()
                .filter(|segment| !segment.ephemeral)
                .cloned()
                .collect();
            if !archival.is_empty() {
                let compact_usage = self
                    .summarize_evicted(&archival, DigestTrigger::MidTurn)
                    .await;
                usage.add(compact_usage);
            }
        }
        self.context.prepare()
    }

    /// `(high, low)` hysteresis watermarks in estimated non-pinned tokens.
    fn watermarks(&self) -> (usize, usize) {
        let prompt = self.context.budget().prompt_tokens();
        if self.options.session.working_set_tokens > 0 {
            let low = self.options.session.working_set_tokens;
            let high = (low * 2).max(low + 64);
            return (high, low);
        }
        let low = (prompt * 45 / 100).max(128);
        let pct = self.options.session.high_watermark_percent.clamp(20, 95) as usize;
        let high = ((prompt * pct / 100).max(low + 64)).min(prompt);
        (high, low)
    }

    /// Precision-gated lexical recall for the new user question. Zero LLM calls;
    /// injects nothing rather than weak distractors.
    fn recall_for_turn(&mut self, input: &str) {
        let policy = &self.options.session;
        if !policy.auto_recall || policy.recall_tokens == 0 || policy.recall_items == 0 {
            self.context.set_turn_recall(None);
            return;
        }
        let query: String = input.chars().take(400).collect();
        let hits = self
            .context
            .auto_recall(&query, policy.recall_tokens, policy.recall_items);
        if hits.is_empty() {
            self.context.set_turn_recall(None);
            return;
        }
        let tokens: usize = hits.iter().map(|hit| hit.tokens).sum();
        let items = hits.len();
        let mut block = String::from(
            "（以下为历史记录中检索到的相关片段，供参考；查原文可用 read_observation）\n",
        );
        for hit in &hits {
            block.push_str(&format!(
                "- [{} · {}] {}\n",
                hit.key,
                hit.label,
                hit.snippet.trim()
            ));
        }
        self.context.set_turn_recall(Some(block));
        self.emit(AgentEvent::Recalled { items, tokens });
    }

    /// Post-turn session hygiene once the user-visible answer is ready.
    ///
    /// Always removes ephemeral repair scaffolding. Completed tool pairs from
    /// earlier turns fold into evidence cards deterministically; whole old turns
    /// are only archived (with one bounded digest pass) once non-pinned history
    /// crosses the high watermark, then cleared down to the low watermark.
    async fn finish_turn_session(&mut self) -> Usage {
        self.context.set_turn_recall(None);
        self.context.purge_ephemeral();
        self.context.fold_tool_pairs_before(
            self.context.current_turn(),
            self.options.session.folded_card_tokens,
        );

        let (high, low) = self.watermarks();
        if self.context.working_set_tokens() <= high {
            return Usage::default();
        }
        let evicted = self.context.evict_oldest_turns(low);
        let archival: Vec<Segment> = evicted
            .into_iter()
            .filter(|segment| !segment.ephemeral)
            .collect();
        if archival.is_empty() {
            return Usage::default();
        }
        self.summarize_evicted(&archival, DigestTrigger::PostTurn)
            .await
    }

    /// Fold archived segments and the previous digest into a fresh compact
    /// session digest using ONE bounded prompt (deterministic fallback on
    /// error or when `auto_digest` is disabled). Ephemeral segments are excluded.
    async fn summarize_evicted(&mut self, evicted: &[Segment], trigger: DigestTrigger) -> Usage {
        let old = self.context.summary().unwrap_or_default().to_owned();
        let digest_tokens = self.options.session.digest_tokens.clamp(64, 1024);
        let prompt_budget = self.context.budget().prompt_tokens().max(256);

        let mut material = String::new();
        for segment in evicted.iter().filter(|segment| !segment.ephemeral) {
            let label = match segment.kind {
                SegmentKind::User => "用户",
                SegmentKind::Assistant => "助手",
                SegmentKind::Tool => segment.tool_name.as_deref().unwrap_or("工具"),
                _ => "记录",
            };
            let text = if let Some(id) = &segment.obs_id {
                format!("{id} {}", segment.text)
            } else {
                segment.text.clone()
            };
            material.push_str(&format!("[{label}] {text}\n"));
        }
        let material_cap = prompt_budget.saturating_sub(digest_tokens).max(128) / 2;
        let material = truncate_to_tokens(&material, material_cap.max(128));
        if material.is_empty() {
            return Usage::default();
        }

        let mut usage = Usage::default();
        let summary = if self.options.session.auto_digest {
            let old_block = if old.is_empty() {
                String::new()
            } else {
                format!("\n旧备忘录：\n{old}\n")
            };
            let prompt = format!(
                "你是小模型的会话备忘录整理器。只做信息搬运与去重，禁止推理、猜测或补充原文没有的内容。\n\
                 把“旧备忘录”与“新归档内容”合并成一份精简备忘录，供上下文紧张的小模型后续查证。\n\
                 规则：\n\
                 1. 只保留：用户目标与硬性约束（含禁止事项）、已确认的结论、关键数字/版本/路径/端口号/错误码、读过的文件与对应 obs 编号、未完成的问题。\n\
                 2. 数字、路径、标识符、obs 编号必须原样照抄（例如 obs-3、端口 5492），不得四舍五入或改写；原文没写的绝不编造。\n\
                 3. 忽略格式纠错、失败重试、寒暄和重复内容；不要复述工具调用的 JSON 结构。\n\
                 4. 最多 6 条短要点，每行一条以“- ”开头，总字数控制在 200 字以内。{old_block}\n新归档内容：\n{material}"
            );
            match self
                .complete_once(vec![Message::user(prompt)], digest_tokens.min(384) as u32)
                .await
            {
                Ok((text, call_usage)) => {
                    usage = call_usage;
                    if text.trim().is_empty() {
                        fallback_summary(&old, evicted)
                    } else {
                        truncate_to_tokens(text.trim(), digest_tokens)
                    }
                }
                Err(err) => {
                    warn!(%err, "session digest failed; using deterministic fallback");
                    fallback_summary(&old, evicted)
                }
            }
        } else {
            fallback_summary(&old, evicted)
        };

        let summary_tokens = estimate_tokens(&summary);
        self.context.set_summary(&summary);
        match trigger {
            DigestTrigger::MidTurn => self.emit(AgentEvent::Compacted {
                evicted: evicted.len(),
                summary_tokens,
            }),
            DigestTrigger::PostTurn => self.emit(AgentEvent::Consolidated {
                evicted: evicted.len(),
                summary_tokens,
            }),
        }
        usage
    }

    /// Map a long material into notes, merge notes until they fit, then run
    /// one final instruction. Used for long input, history and file QA.
    async fn hierarchical(
        &self,
        material: &str,
        map_prompt: &str,
        merge_prompt: &str,
        final_prompt: &str,
        max_output: u32,
    ) -> Result<ReduceOutcome, AgentError> {
        let budget = self.context.budget().prompt_tokens().max(256);
        let chunk_tokens = budget
            .saturating_sub(160)
            .clamp(128, (budget * 2) / 3)
            .max(128);
        let mut chunks = split_text_by_tokens(material, chunk_tokens, chunk_tokens / 8);
        let total_chunks = chunks.len();
        chunks.truncate(self.options.max_map_chunks.max(1));
        let chunk_count = chunks.len();
        let truncated = total_chunks > chunk_count;
        if chunks.is_empty() {
            return Ok(ReduceOutcome {
                text: String::new(),
                usage: Usage::default(),
                chunks: 0,
                truncated: false,
            });
        }

        let mut usage = Usage::default();
        let mut notes = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            let prompt = format!(
                "{map_prompt}\n\n片段（第 {}-{} 行）：\n{}",
                chunk.start_line, chunk.end_line, chunk.text
            );
            let (text, call_usage) = self.complete_once(vec![Message::user(prompt)], 192).await?;
            usage.add(call_usage);
            notes.push(format!(
                "[第 {}-{} 行]\n{text}",
                chunk.start_line, chunk.end_line
            ));
        }

        let merge_cap = budget.saturating_sub(160).max(128);
        loop {
            let joined = notes.join("\n\n");
            if notes.len() <= 1 || estimate_tokens(&joined) <= merge_cap {
                break;
            }
            let groups = pack_notes(&notes, merge_cap);
            if groups.len() >= notes.len() {
                break;
            }
            let mut merged = Vec::with_capacity(groups.len());
            for group in groups {
                let prompt = format!(
                    "{merge_prompt}\n\n{}",
                    truncate_to_tokens(&group.join("\n\n"), merge_cap)
                );
                let (text, call_usage) =
                    self.complete_once(vec![Message::user(prompt)], 192).await?;
                usage.add(call_usage);
                merged.push(text);
            }
            notes = merged;
        }

        let notes = truncate_to_tokens(&notes.join("\n\n"), merge_cap);
        let prompt = format!("{final_prompt}\n\n材料摘录：\n{notes}");
        let (text, call_usage) = self
            .complete_once(vec![Message::user(prompt)], max_output.max(1))
            .await?;
        usage.add(call_usage);
        Ok(ReduceOutcome {
            text,
            usage,
            chunks: chunk_count,
            truncated,
        })
    }

    /// One model call for the agent loop: aggregated by default, or streamed
    /// through `EnvelopeStreamDecoder` so only user-visible text reaches
    /// `AgentEvent::TokenDelta` subscribers.
    async fn complete_turn(
        &self,
        request: CompletionRequest,
        usage: &mut Usage,
    ) -> Result<(String, FinishReason, String), AgentError> {
        let policy = self.options.retry;
        if !self.options.stream_tokens {
            let mut retries = 0usize;
            loop {
                match self.provider.complete(request.clone()).await {
                    Ok(completion) => {
                        usage.add(completion.usage);
                        return Ok((completion.text, completion.finish, String::new()));
                    }
                    Err(err) => {
                        if !self.can_retry(&err, retries, policy) {
                            return Err(err.into());
                        }
                        retries += 1;
                        self.backoff_and_emit(&err.to_string(), retries, policy)
                            .await;
                    }
                }
            }
        }

        let mut retries = 0usize;
        loop {
            match self.stream_once(request.clone(), usage).await {
                Ok(done) => return Ok(done),
                Err((err, visible_emitted)) => {
                    // Once visible text has reached the UI, retrying would
                    // duplicate it; only retry clean attempts.
                    let retryable = match &err {
                        AgentError::Provider(provider_err) => {
                            self.can_retry(provider_err, retries, policy)
                        }
                        _ => false,
                    };
                    if visible_emitted > 0 || !retryable {
                        return Err(err);
                    }
                    retries += 1;
                    self.backoff_and_emit(&err.to_string(), retries, policy)
                        .await;
                }
            }
        }
    }

    fn can_retry(&self, err: &ProviderError, retries: usize, policy: RetryPolicy) -> bool {
        retries < policy.max_retries && err.is_retryable()
    }

    async fn backoff_and_emit(&self, reason: &str, retry: usize, policy: RetryPolicy) {
        let delay_ms = policy.delay_ms_for(retry);
        self.emit(AgentEvent::Retrying {
            retry,
            max_retries: policy.max_retries,
            delay_ms,
            reason: reason.to_owned(),
        });
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
    }

    /// One streaming model-call attempt. Returns `(raw, finish, visible)` on a
    /// clean `Finished` event; a stream that ends without `Finished` is a failure.
    /// `visible` is every user-visible delta emitted by this attempt.
    /// The `usize` in `Err` is how many visible answer chunks were emitted.
    async fn stream_once(
        &self,
        request: CompletionRequest,
        usage: &mut Usage,
    ) -> Result<(String, FinishReason, String), (AgentError, usize)> {
        let mut stream = self
            .provider
            .complete_stream(request)
            .await
            .map_err(|err| (AgentError::Provider(err), 0))?;
        let mut raw = String::new();
        let mut finish = FinishReason::Stop;
        let mut attempt_usage = Usage::default();
        let mut decoder = EnvelopeStreamDecoder::new();
        let plain = self.options.plain_chat;
        let mut visible = String::new();
        let mut finished = false;
        while let Some(event) = stream.next().await {
            match event {
                Ok(StreamEvent::Text(delta)) => {
                    let visible_delta = if plain {
                        delta.clone()
                    } else {
                        decoder.feed(&delta)
                    };
                    raw.push_str(&delta);
                    if !visible_delta.is_empty() {
                        if !self.hold_visible {
                            self.emit(AgentEvent::TokenDelta {
                                text: visible_delta.clone(),
                            });
                        }
                        visible.push_str(&visible_delta);
                    }
                }
                Ok(StreamEvent::Finished {
                    usage: u,
                    finish: f,
                }) => {
                    attempt_usage.add(u);
                    finish = f;
                    finished = true;
                }
                Err(err) => {
                    return Err((AgentError::Provider(err), usize::from(!self.hold_visible && !visible.is_empty())));
                }
            }
        }
        if !finished {
            return Err((
                AgentError::Provider(ProviderError::Stream(
                    "provider stream closed before completion".to_owned(),
                )),
                usize::from(!self.hold_visible && !visible.is_empty()),
            ));
        }
        let tail = if plain {
            String::new()
        } else {
            decoder.finish()
        };
        if !tail.is_empty() {
            visible.push_str(&tail);
            if !self.hold_visible {
                self.emit(AgentEvent::TokenDelta { text: tail });
            }
        }
        usage.add(attempt_usage);
        Ok((raw, finish, visible))
    }

    async fn complete_once(
        &self,
        messages: Vec<Message>,
        max_tokens: u32,
    ) -> Result<(String, Usage), AgentError> {
        let request = self.request(messages, max_tokens);
        let policy = self.options.retry;
        let mut retries = 0usize;
        loop {
            match self.provider.complete(request.clone()).await {
                Ok(completion) => return Ok((completion.text, completion.usage)),
                Err(err) => {
                    if !self.can_retry(&err, retries, policy) {
                        return Err(AgentError::Provider(err));
                    }
                    retries += 1;
                    self.backoff_and_emit(&err.to_string(), retries, policy)
                        .await;
                }
            }
        }
    }

    fn model_for_request(&self) -> String {
        if self.active_model.trim().is_empty() {
            self.provider.model().to_owned()
        } else {
            self.active_model.clone()
        }
    }

    fn request(&self, messages: Vec<Message>, max_tokens: u32) -> CompletionRequest {
        // Never ask for more output tokens than ContextBudget reserved, so
        // prompt + completion always stay inside the model's context window.
        let reserve = self.context.budget().reserve_output_tokens.max(1) as u32;
        CompletionRequest {
            model: self.model_for_request(),
            messages,
            max_tokens: max_tokens.max(1).min(reserve),
            temperature: self.options.temperature,
            stop: Vec::new(),
            grammar_gbnf: None,
        }
    }

    /// Request for a tool-protocol turn: constrain decoding on workers that
    /// support GBNF so small models emit a valid envelope instead of drifting
    /// into ad-hoc JSON shapes. Auxiliary (non-envelope) calls use `request`.
    fn envelope_request(
        &self,
        messages: Vec<Message>,
        max_tokens: u32,
        choice: ToolChoice,
    ) -> CompletionRequest {
        let mut req = self.request(messages, max_tokens);
        if !self.options.plain_chat && !self.tool_specs.is_empty() {
            req.grammar_gbnf = Some(super::grammar::tool_envelope_grammar(
                &self.tool_specs,
                &choice,
            ));
        }
        req
    }

    async fn execute_tool(&mut self, name: &str, arguments: &Value) -> Result<String, ToolError> {
        // Small models often emit `file_path` / `filename` instead of `path`;
        // normalize once so every file tool accepts them.
        let normalized;
        let arguments = if arguments.get("path").and_then(Value::as_str).is_none()
            && matches!(
                name,
                "outline_file"
                    | "search_file"
                    | "read_file"
                    | "edit_file"
                    | "write_file"
                    | "list_tree"
                    | "make_dir"
                    | "delete_file"
            )
            && let Some(alias) = arguments
                .get("file_path")
                .or_else(|| arguments.get("filename"))
                .and_then(Value::as_str)
        {
            let mut value = arguments.clone();
            value["path"] = Value::String(alias.to_owned());
            normalized = value;
            &normalized
        } else {
            arguments
        };
        match name {
            "outline_file" => {
                let path = required_str(name, arguments, "path")?;
                let outline = match self.workspace.outline(path) {
                    Ok(outline) => outline,
                    Err(err) => {
                        if let Some(listing) = self.dir_fallback_result(path) {
                            return Ok(listing);
                        }
                        return Err(err.into());
                    }
                };
                let mut out = format!(
                    "{} 结构大纲（共 {} 行，列出 {} 项{}）：\n",
                    outline.path,
                    outline.total_lines,
                    outline.entries.len(),
                    if outline.truncated {
                        "，已截断"
                    } else {
                        ""
                    }
                );
                for entry in &outline.entries {
                    out.push_str(&format!(
                        "L{} [{}] {}\n",
                        entry.line, entry.kind, entry.text
                    ));
                }
                Ok(out.trim_end().to_owned())
            }
            "search_file" => {
                let path = required_str(name, arguments, "path")?;
                let query = required_str(name, arguments, "query")?;
                let max_hits = optional_usize(name, arguments, "max_hits")?;
                let hits = match self.workspace.search(path, query, max_hits) {
                    Ok(hits) => hits,
                    Err(err) => {
                        if let Some(listing) = self.dir_fallback_result(path) {
                            return Ok(listing);
                        }
                        return Err(err.into());
                    }
                };
                if hits.is_empty() {
                    return Ok(format!("{path} 中未找到包含“{query}”的行。"));
                }
                let mut out = format!("{path} 搜索“{query}”命中 {} 行：\n", hits.len());
                for hit in &hits {
                    out.push_str(&format!("L{}: {}\n", hit.line, hit.text));
                }
                Ok(out)
            }
            "read_file" => {
                let path = required_str(name, arguments, "path")?;
                let start_line = optional_usize(name, arguments, "start_line")?;
                let max_lines = optional_usize(name, arguments, "max_lines")?.or(Some(80));
                let max_chars = self
                    .options
                    .session
                    .tool_preview_tokens
                    .saturating_mul(5)
                    .clamp(800, 6000);
                let window =
                    match self
                        .workspace
                        .read_window(path, start_line, max_lines, Some(max_chars))
                    {
                        Ok(window) => window,
                        Err(err) => {
                            if let Some(listing) = self.dir_fallback_result(path) {
                                return Ok(listing);
                            }
                            return Err(err.into());
                        }
                    };
                Ok(format_file_window(&window))
            }
            "edit_file" => {
                let path = required_str(name, arguments, "path")?;
                let old_text = ["old_text", "old_string", "old_str"]
                    .iter()
                    .find_map(|k| arguments.get(*k).and_then(Value::as_str))
                    .ok_or_else(|| ToolError::InvalidArguments {
                        tool: name.to_owned(),
                        message: "`old_text` must be a string (file text to replace)".to_owned(),
                    })?;
                // Empty new_text is valid: it deletes the matched block.
                let new_text = ["new_text", "new_string", "new_str"]
                    .iter()
                    .find_map(|k| arguments.get(*k).and_then(Value::as_str))
                    .ok_or_else(|| ToolError::InvalidArguments {
                        tool: name.to_owned(),
                        message: "`new_text` must be a string (replacement text)".to_owned(),
                    })?;
                let replace_all = arguments
                    .get("replace_all")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.workspace
                    .edit_text(path, old_text, new_text, replace_all)
                    .map_err(ToolError::Failed)
            }
            "write_file" => {
                let path = required_str(name, arguments, "path")?;
                // Empty content is valid (creating an empty file).
                let content = ["content", "text"]
                    .iter()
                    .find_map(|k| arguments.get(*k).and_then(Value::as_str))
                    .ok_or_else(|| ToolError::InvalidArguments {
                        tool: name.to_owned(),
                        message: "`content` must be a string (text to write)".to_owned(),
                    })?;
                let append = arguments
                    .get("append")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.workspace
                    .write_text(path, content, append)
                    .map_err(ToolError::Failed)
            }
            "list_tree" => {
                let path = arguments.get("path").and_then(Value::as_str).unwrap_or("");
                let max_depth = optional_usize(name, arguments, "max_depth")?.unwrap_or(3);
                self.workspace
                    .list_tree(path, max_depth)
                    .map_err(ToolError::Failed)
            }
            "make_dir" => {
                let path = required_str(name, arguments, "path")?;
                self.workspace.make_dir(path).map_err(ToolError::Failed)
            }
            "delete_file" => {
                let path = required_str(name, arguments, "path")?;
                self.workspace.delete_entry(path).map_err(ToolError::Failed)
            }
            "move_file" => {
                let from = ["from", "source", "old_path", "path"]
                    .iter()
                    .find_map(|k| arguments.get(*k).and_then(Value::as_str))
                    .ok_or_else(|| ToolError::InvalidArguments {
                        tool: name.to_owned(),
                        message: "`from` must be the source path string".to_owned(),
                    })?;
                let to = ["to", "destination", "new_path"]
                    .iter()
                    .find_map(|k| arguments.get(*k).and_then(Value::as_str))
                    .ok_or_else(|| ToolError::InvalidArguments {
                        tool: name.to_owned(),
                        message: "`to` must be the destination path string".to_owned(),
                    })?;
                let overwrite = arguments
                    .get("overwrite")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.workspace
                    .move_path(from, to, overwrite)
                    .map_err(ToolError::Failed)
            }
            "list_dir" => {
                let path = arguments.get("path").and_then(Value::as_str).unwrap_or("");
                self.dir_listing_text(path)
            }
            "read_observation" => {
                let id = required_str(name, arguments, "id")?;
                let policy = &self.options.session;
                let hard_cap = policy
                    .observation_read_tokens
                    .min(self.context.budget().prompt_tokens() / 4)
                    .max(64);
                let max_tokens = optional_usize(name, arguments, "max_tokens")?
                    .unwrap_or(policy.observation_read_tokens)
                    .clamp(32, hard_cap);
                let start_line = optional_usize(name, arguments, "start_line")?;
                let query = arguments
                    .get("query")
                    .and_then(Value::as_str)
                    .filter(|q| !q.trim().is_empty());
                self.context
                    .observation_window(id, start_line, query, max_tokens)
                    .ok_or_else(|| ToolError::ObservationNotFound(id.to_owned()))
            }
            "recall_context" => {
                let query = required_str(name, arguments, "query")?;
                let policy = &self.options.session;
                // Pull is wide: explicit search requests get a roomier budget
                // than automatic push injection.
                let pull_default = policy.recall_tokens.max(360);
                let cap = pull_default
                    .min(self.context.budget().prompt_tokens() / 3)
                    .max(64);
                let max_tokens = optional_usize(name, arguments, "max_tokens")?
                    .unwrap_or(pull_default)
                    .clamp(32, cap);
                let hits = self
                    .context
                    .recall(query, max_tokens, policy.recall_items.max(4));
                if hits.is_empty() {
                    return Ok(
                        "没有找到匹配的历史对话或工具记录（可能尚未发生或已被清理）。".to_owned(),
                    );
                }
                let mut out = String::new();
                for hit in hits {
                    out.push_str(&format!(
                        "- [{} · {}]\n{}\n",
                        hit.key, hit.label, hit.snippet
                    ));
                }
                Ok(out)
            }
            other => self.tools.execute(other, arguments).await,
        }
    }

    fn dir_listing_text(&self, path: &str) -> Result<String, ToolError> {
        let entries = self.workspace.list_dir(path)?;
        Ok(format_dir_entries(path, &entries))
    }

    /// Small models sometimes pass a directory (e.g. `"."`) to a file tool.
    /// Instead of failing outright, hand back the directory listing plus a
    /// corrective hint so the next round can target the right file directly.
    fn dir_fallback_result(&self, path: &str) -> Option<String> {
        let entries = self.workspace.list_dir(path).ok()?;
        let label = display_dir_label(path);
        Some(format!(
            "提示：路径 {label} 是目录而不是文件，以下是它的内容。请改用 list_dir 查看子目录，或对具体文件路径调用 read_file/search_file/outline_file。\n{}",
            format_dir_entries(path, &entries)
        ))
    }

    fn emit(&self, event: AgentEvent) {
        if let Some(events) = &self.events {
            let _ = events.send(event);
        }
    }
}

fn display_dir_label(path: &str) -> &str {
    let clean = path.trim().trim_end_matches('/');
    if clean.is_empty() { "." } else { clean }
}

fn format_dir_entries(path: &str, entries: &[crate::workspace::DirEntry]) -> String {
    let label = display_dir_label(path);
    if entries.is_empty() {
        return format!("目录 {label} 为空（0 项）。");
    }
    let mut out = format!("目录 {label} 的内容（共 {} 项）：\n", entries.len());
    for entry in entries {
        if entry.is_dir {
            out.push_str(&format!("- [目录] {}/\n", entry.path));
        } else {
            out.push_str(&format!("- [文件] {}（{} B）\n", entry.path, entry.size));
        }
    }
    out.push_str("（向用户列举时请用 Markdown 无序列表逐行列出文件名，不要拼成一行逗号分隔）");
    out
}

fn required_str<'a>(tool: &str, arguments: &'a Value, field: &str) -> Result<&'a str, ToolError> {
    arguments
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| ToolError::InvalidArguments {
            tool: tool.to_owned(),
            message: format!("`{field}` must be a non-empty string"),
        })
}

fn optional_usize(tool: &str, arguments: &Value, field: &str) -> Result<Option<usize>, ToolError> {
    match arguments.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(|value| Some(value as usize))
            .ok_or_else(|| ToolError::InvalidArguments {
                tool: tool.to_owned(),
                message: format!("`{field}` must be a non-negative integer"),
            }),
    }
}

fn format_file_window(window: &crate::workspace::FileWindow) -> String {
    let mut out = format!(
        "{} 第 {}-{} 行 / 共 {} 行\n",
        window.path, window.start_line, window.end_line, window.total_lines
    );
    for (offset, line) in window.text.lines().enumerate() {
        out.push_str(&format!("L{}: {}\n", window.start_line + offset, line));
    }
    if let Some(next) = window.next_start_line {
        out.push_str(&format!(
            "（未完，继续读用 start_line={next}；也可先 search_file 定位）"
        ));
    } else if window.line_truncated {
        out.push_str("（末行因过长被截断，可用 search_file 查后续部分）");
    }
    out.trim_end().to_owned()
}

/// Group notes so each merge prompt stays under `limit` estimated tokens.
fn pack_notes(notes: &[String], limit: usize) -> Vec<Vec<String>> {
    let mut groups = Vec::new();
    let mut current = Vec::new();
    let mut tokens = 0usize;
    for note in notes {
        let note_tokens = estimate_tokens(note);
        if !current.is_empty() && tokens + note_tokens > limit {
            groups.push(std::mem::take(&mut current));
            tokens = 0;
        }
        current.push(note.clone());
        tokens = tokens.saturating_add(note_tokens);
    }
    if !current.is_empty() {
        groups.push(current);
    }
    groups
}

fn fallback_summary(old: &str, evicted: &[Segment]) -> String {
    let mut text = String::new();
    if !old.is_empty() {
        text.push_str(old);
        text.push('\n');
    }
    for segment in evicted.iter().filter(|segment| !segment.ephemeral) {
        let first = segment.text.lines().next().unwrap_or_default();
        text.push_str(&format!("[{:?}] {first}\n", segment.kind));
    }
    truncate_to_tokens(&text, 220)
}

fn looks_like_envelope(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with('{') || text.contains("\"action\"")
}

fn with_line_numbers(text: &str) -> String {
    text.lines()
        .enumerate()
        .map(|(index, line)| format!("{:>5}: {line}", index + 1))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, sync::Mutex};

    use super::*;
    use crate::provider::Completion;

    struct MockProvider {
        replies: Mutex<VecDeque<Completion>>,
        requests: Mutex<Vec<CompletionRequest>>,
    }

    impl MockProvider {
        fn with(replies: Vec<Completion>) -> Self {
            Self {
                replies: Mutex::new(replies.into()),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<CompletionRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl ChatProvider for MockProvider {
        fn model(&self) -> &str {
            "mock"
        }

        async fn complete(&self, request: CompletionRequest) -> Result<Completion, ProviderError> {
            self.requests.lock().unwrap().push(request);
            Ok(self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Completion {
                    text: r#"{"action":"final","content":"done"}"#.to_owned(),
                    usage: Usage::default(),
                    finish: FinishReason::Stop,
                }))
        }
    }

    fn reply(text: &str) -> Completion {
        Completion {
            text: text.to_owned(),
            usage: Usage::new(10, 5),
            finish: FinishReason::Stop,
        }
    }

    fn workspace() -> Workspace {
        let root = std::env::temp_dir().join(format!(
            "bicycle-llm-agent-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let workspace = Workspace::open(root).unwrap();
        std::fs::write(
            workspace.root().join("notes.txt"),
            (1..=300)
                .map(|line| format!("line {line}"))
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        workspace
    }

    fn options() -> AgentOptions {
        AgentOptions {
            budget: ContextBudget::new(1024, 128),
            ..AgentOptions::default()
        }
    }

    #[tokio::test]
    async fn a_tool_round_feeds_a_bounded_result_back() {
        let provider = MockProvider::with(vec![
            reply(
                r#"{"action":"tool","name":"read_file","arguments":{"path":"notes.txt","max_lines":5}}"#,
            ),
            reply(r#"{"action":"final","content":"读完了"}"#),
        ]);
        let mut agent = Agent::new(provider, workspace(), options());
        let outcome = agent.run("读 notes.txt").await.unwrap();
        assert_eq!(outcome.text, "读完了");
        assert_eq!(outcome.rounds, 2);
        assert_eq!(agent.context().observations().len(), 1);
    }

    #[tokio::test]
    async fn action_as_tool_name_envelope_executes_tool() {
        let provider = MockProvider::with(vec![
            reply(r#"{"action":"list_dir","arguments":{}}"#),
            reply(r#"{"action":"final","content":"目录里有 notes.txt"}"#),
        ]);
        let mut agent = Agent::new(provider, workspace(), options());
        let outcome = agent.run("工作目录里面有哪些文件？").await.unwrap();
        assert_eq!(outcome.text, "目录里有 notes.txt");
        assert_eq!(outcome.rounds, 2);
        assert_eq!(agent.context().observations().len(), 1);
        let requests = agent.provider.requests();
        assert!(requests[0].grammar_gbnf.is_some());
        assert!(requests[1].grammar_gbnf.is_some());
    }

    #[tokio::test]
    async fn file_tool_on_directory_falls_back_to_clean_listing() {
        let provider = MockProvider::with(vec![
            reply(r#"{"action":"tool","name":"outline_file","arguments":{"path":"."}}"#),
            reply(r#"{"action":"tool","name":"list_dir","arguments":{"path":"."}}"#),
            reply(r#"{"action":"final","content":"已列出"}"#),
        ]);
        let mut agent = Agent::new(provider, workspace(), options());
        agent.run("目录里有哪些文件").await.unwrap();
        let requests = agent.provider.requests();
        let texts: Vec<&str> = requests
            .iter()
            .flat_map(|r| r.messages.iter())
            .map(|m| m.content.as_str())
            .collect();
        let fallback = texts
            .iter()
            .find(|t| t.contains("是目录而不是文件"))
            .expect("directory fallback text");
        assert!(fallback.contains("[文件] notes.txt"));
        assert!(!fallback.contains("./notes.txt"));
        let listing = texts
            .iter()
            .find(|t| t.contains("Markdown 无序列表"))
            .expect("structured list_dir output");
        assert!(listing.contains("- [文件] notes.txt（"));
        assert!(!listing.contains("./notes.txt"));
    }

    enum FlakyStep {
        ApiErr(u16),
        RawChunks(&'static str),
        Reply(&'static str),
    }

    struct FlakyProvider {
        steps: std::sync::Mutex<std::collections::VecDeque<FlakyStep>>,
        attempts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl ChatProvider for FlakyProvider {
        fn model(&self) -> &str {
            "flaky-model"
        }

        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<crate::provider::Completion, ProviderError> {
            self.attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match self.steps.lock().unwrap().pop_front() {
                Some(FlakyStep::ApiErr(status)) => Err(ProviderError::Api {
                    status,
                    message: "simulated failure".to_owned(),
                }),
                Some(FlakyStep::Reply(text)) => Ok(crate::provider::Completion {
                    text: text.to_owned(),
                    usage: Usage::new(5, 3),
                    finish: FinishReason::Stop,
                }),
                _ => Err(ProviderError::Stream("unexpected empty script".into())),
            }
        }

        async fn complete_stream(
            &self,
            _request: CompletionRequest,
        ) -> Result<crate::provider::CompletionStream, ProviderError> {
            self.attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let step = self.steps.lock().unwrap().pop_front();
            let (tx, rx) = mpsc::channel(16);
            match step {
                Some(FlakyStep::ApiErr(status)) => {
                    return Err(ProviderError::Api {
                        status,
                        message: "simulated dispatch failure".to_owned(),
                    });
                }
                Some(FlakyStep::RawChunks(text)) => {
                    let _ = tx.send(Ok(StreamEvent::Text(text.to_owned()))).await;
                    // Drop `tx` without `Finished`: simulates mid-stream drop.
                }
                Some(FlakyStep::Reply(text)) => {
                    let _ = tx.send(Ok(StreamEvent::Text(text.to_owned()))).await;
                    let _ = tx
                        .send(Ok(StreamEvent::Finished {
                            usage: Usage::new(5, 3),
                            finish: FinishReason::Stop,
                        }))
                        .await;
                }
                None => {}
            }
            Ok(crate::provider::CompletionStream::from_receiver(rx))
        }
    }

    fn retry_test_options(plain_chat: bool) -> AgentOptions {
        AgentOptions {
            budget: ContextBudget::new(1024, 128),
            plain_chat,
            stream_tokens: true,
            retry: RetryPolicy {
                max_retries: 3,
                base_delay_ms: 1,
                max_delay_ms: 2,
            },
            ..AgentOptions::default()
        }
    }

    fn flaky(
        steps: Vec<FlakyStep>,
    ) -> (
        FlakyProvider,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        (
            FlakyProvider {
                steps: std::sync::Mutex::new(steps.into()),
                attempts: attempts.clone(),
            },
            attempts,
        )
    }

    #[tokio::test]
    async fn retries_504_and_broken_stream_and_recovers_without_duplicates() {
        let (provider, attempts) = flaky(vec![
            FlakyStep::ApiErr(504),
            FlakyStep::RawChunks(r#"{"action":"tool","name":"read_file","arguments":{"path":"a"#),
            FlakyStep::Reply(r#"{"action":"final","content":"重试后成功"}"#),
        ]);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut agent =
            Agent::new(provider, workspace(), retry_test_options(false)).with_events(tx);
        let outcome = agent.run("你好").await.unwrap();
        assert_eq!(outcome.text, "重试后成功");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);

        let mut retries = Vec::new();
        let mut visible = String::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                AgentEvent::Retrying { retry, .. } => retries.push(retry),
                AgentEvent::TokenDelta { text } => visible.push_str(&text),
                _ => {}
            }
        }
        assert_eq!(retries, vec![1, 2]);
        assert_eq!(
            visible, "重试后成功",
            "failed attempt must not leak partial text"
        );
    }

    #[tokio::test]
    async fn retries_at_most_three_times_then_fails() {
        let (provider, attempts) = flaky(vec![
            FlakyStep::ApiErr(503),
            FlakyStep::ApiErr(503),
            FlakyStep::ApiErr(503),
            FlakyStep::ApiErr(503),
            FlakyStep::Reply("不应到达"),
        ]);
        let mut agent = Agent::new(provider, workspace(), retry_test_options(true));
        assert!(agent.run("你好").await.is_err());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn non_retryable_400_is_not_retried() {
        let (provider, attempts) =
            flaky(vec![FlakyStep::ApiErr(400), FlakyStep::Reply("不应到达")]);
        let mut agent = Agent::new(provider, workspace(), retry_test_options(true));
        assert!(agent.run("你好").await.is_err());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn broken_stream_after_visible_text_is_not_retried_or_duplicated() {
        let (provider, attempts) = flaky(vec![
            FlakyStep::RawChunks("已经展示给用户的前半段"),
            FlakyStep::Reply("不应到达"),
        ]);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(provider, workspace(), retry_test_options(true)).with_events(tx);
        assert!(agent.run("你好").await.is_err());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);

        let mut visible = String::new();
        while let Ok(event) = rx.try_recv() {
            if let AgentEvent::TokenDelta { text } = event {
                visible.push_str(&text);
            }
        }
        assert_eq!(visible, "已经展示给用户的前半段");
    }

    #[tokio::test]
    async fn plain_chat_turns_are_not_grammar_constrained() {
        let provider = MockProvider::with(vec![reply("普通回答")]);
        let mut opts = options();
        opts.plain_chat = true;
        let mut agent = Agent::new(provider, workspace(), opts);
        agent.run("打个招呼").await.unwrap();
        let requests = agent.provider.requests();
        assert!(requests.iter().all(|r| r.grammar_gbnf.is_none()));
    }

    #[tokio::test]
    async fn malformed_envelope_gets_one_corrective_round() {
        let provider = MockProvider::with(vec![
            reply(r#"{"action":"tool","name":"read_file""#),
            reply(r#"{"action":"final","content":"fixed"}"#),
        ]);
        let mut agent = Agent::new(provider, workspace(), options());
        let outcome = agent.run("do it").await.unwrap();
        assert_eq!(outcome.text, "fixed");
        let requests = agent.provider.requests();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[1]
                .messages
                .last()
                .unwrap()
                .content
                .contains("合法的工具信封")
        );
    }

    #[tokio::test]
    async fn last_round_tool_call_is_returned_unexecuted() {
        let provider = MockProvider::with(vec![reply(
            r#"{"action":"tool","name":"read_file","arguments":{"path":"notes.txt"}}"#,
        )]);
        let mut options = options();
        options.max_rounds = 1;
        let mut agent = Agent::new(provider, workspace(), options);
        let outcome = agent.run("读文件").await.unwrap();
        assert_eq!(outcome.finish, FinishReason::ToolCalls);
        assert_eq!(outcome.tool_calls.unwrap()[0].name, "read_file");
        assert!(agent.context().observations().is_empty());
    }

    #[tokio::test]
    async fn deep_read_maps_file_windows_within_the_budget() {
        let provider = MockProvider::with(vec![
            reply("第 1 段：相关事实 A"),
            reply("第 2 段：相关事实 B"),
            reply("综合答案（第 1-2 段）"),
        ]);
        let mut options = options();
        options.budget = ContextBudget::new(512, 128);
        options.max_map_chunks = 2;
        let mut agent = Agent::new(provider, workspace(), options);
        let outcome = agent
            .deep_read("notes.txt", "文件里有什么？")
            .await
            .unwrap();
        assert_eq!(outcome.chunks, 2);
        assert_eq!(outcome.answer, "综合答案（第 1-2 段）");
        let requests = agent.provider.requests();
        assert!(requests.len() >= 3);
        let budget = agent.context().budget().prompt_tokens();
        for request in requests {
            let used: usize = request
                .messages
                .iter()
                .map(|message| estimate_tokens(&message.content))
                .sum();
            assert!(used <= budget, "request used {used} > {budget}");
        }
    }

    struct EchoTools;

    impl Toolset for EchoTools {
        fn specs(&self) -> Vec<ToolSpec> {
            vec![ToolSpec {
                name: "echo".to_owned(),
                description: "echo the arguments".to_owned(),
                parameters: serde_json::json!({ "type": "object" }),
            }]
        }

        async fn execute(&self, name: &str, arguments: &Value) -> Result<String, ToolError> {
            if name != "echo" {
                return Err(ToolError::UnknownTool {
                    name: name.to_owned(),
                });
            }
            Ok(format!("echo:{arguments}"))
        }
    }

    #[tokio::test]
    async fn embedder_tools_join_the_protocol_and_execute() {
        let provider = MockProvider::with(vec![
            reply(r#"{"action":"tool","name":"echo","arguments":{"x":1}}"#),
            reply(r#"{"action":"final","content":"heard it"}"#),
        ]);
        let mut agent = Agent::with_tools(provider, workspace(), options(), EchoTools);
        let outcome = agent.run("say it").await.unwrap();
        assert_eq!(outcome.text, "heard it");
        assert_eq!(agent.context().observations().len(), 1);
        let first = agent.provider.requests().remove(0);
        assert!(
            first.messages[0].content.contains("echo"),
            "protocol lists embedder tools"
        );
    }

    /// Mock that recognises digest prompts and answers them deterministically,
    /// while serving scripted replies for normal agent rounds.
    struct SessionMock {
        replies: Mutex<VecDeque<String>>,
        requests: Mutex<Vec<CompletionRequest>>,
        digest_calls: std::sync::atomic::AtomicUsize,
        digest_text: String,
    }

    impl SessionMock {
        fn new(replies: &[&str], digest_text: &str) -> Self {
            Self {
                replies: Mutex::new(replies.iter().map(|s| (*s).to_owned()).collect()),
                requests: Mutex::new(Vec::new()),
                digest_calls: std::sync::atomic::AtomicUsize::new(0),
                digest_text: digest_text.to_owned(),
            }
        }
    }

    impl ChatProvider for SessionMock {
        fn model(&self) -> &str {
            "small-edge-model"
        }

        async fn complete(&self, request: CompletionRequest) -> Result<Completion, ProviderError> {
            let is_digest = request
                .messages
                .iter()
                .any(|m| m.content.contains("会话备忘录整理器"));
            let text = if is_digest {
                self.digest_calls
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.digest_text.clone()
            } else {
                self.replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| r#"{"action":"final","content":"ok"}"#.to_owned())
            };
            self.requests.lock().unwrap().push(request);
            Ok(Completion {
                text,
                usage: Usage::new(10, 5),
                finish: FinishReason::Stop,
            })
        }
    }

    fn edge_options() -> AgentOptions {
        AgentOptions {
            budget: ContextBudget::new(900, 120),
            session: SessionPolicy {
                working_set_tokens: 80,
                digest_tokens: 96,
                ..SessionPolicy::default()
            },
            ..options()
        }
    }

    fn assert_prompt_well_formed(agent_requests: &[CompletionRequest], budget: ContextBudget) {
        for req in agent_requests {
            let mut seen_non_system = false;
            for message in &req.messages {
                if message.role == Role::System {
                    assert!(
                        !seen_non_system,
                        "system message appeared after conversation turn"
                    );
                } else {
                    seen_non_system = true;
                }
            }
            assert!(
                req.max_tokens <= budget.reserve_output_tokens as u32,
                "max_tokens {} exceeded reserve {}",
                req.max_tokens,
                budget.reserve_output_tokens
            );
            let prompt_tokens: usize = req
                .messages
                .iter()
                .map(|m| estimate_tokens(&m.content) + 4)
                .sum();
            assert!(
                prompt_tokens <= budget.prompt_tokens() + 48,
                "prompt estimate {prompt_tokens} exceeded budget {}",
                budget.prompt_tokens()
            );
        }
    }

    #[tokio::test]
    async fn post_turn_consolidation_and_auto_recall_surface_early_facts() {
        let mock = SessionMock::new(
            &[
                r#"{"action":"final","content":"已记住：项目代号 BlueFalcon，端口 5492"}"#,
                r#"{"action":"final","content":"好的，换个话题"}"#,
                r#"{"action":"final","content":"端口是 5492"}"#,
            ],
            "项目代号 BlueFalcon；数据库端口 5492。",
        );
        let mut options = edge_options();
        options.max_output_tokens = 128;
        options.session.working_set_tokens = 85;
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        // Keep a handle to inspect requests before moving the mock into Agent.
        let shared = SharedMock::new(mock);
        let mut agent = Agent::new(shared.clone(), workspace(), options).with_events(event_tx);
        let budget = agent.context().budget();

        agent
            .run("记住这个重要配置：项目代号 BlueFalcon，数据库端口是 5492，后面我会问到你这个关键信息。请把代号、端口号以及所属的数据库环境都牢牢记在心里，之后讨论部署方案时还需要反复核对这一组配置参数。")
            .await
            .unwrap();
        agent
            .run("顺便聊点完全无关的话题：今天天气真不错，我们一起去公园散步聊聊天吧，顺便说说周末想去哪里爬山或者野餐，最近工作压力有点大，正好趁着阳光好的时候出门走走放松一下心情。")
            .await
            .unwrap();
        assert!(
            agent.context().summary().is_some(),
            "session digest created"
        );

        let before = shared.requests().len();
        let outcome = agent.run("BlueFalcon 数据库端口是多少？").await.unwrap();
        assert_eq!(outcome.text, "端口是 5492");

        let requests = shared.requests();
        assert_prompt_well_formed(&requests, budget);

        // Static system protocol stays byte-identical first message (KV cache prefix reuse).
        let loop_requests: Vec<_> = requests
            .iter()
            .filter(|r| r.messages.first().is_some_and(|m| m.role == Role::System))
            .collect();
        let first_system = loop_requests[0].messages[0].content.clone();
        assert!(
            loop_requests
                .iter()
                .all(|r| r.messages[0].content == first_system),
            "static system prefix must stay identical"
        );

        // The new user turn's main model call received recalled exact detail (5492).
        let recall_request = requests[before..]
            .iter()
            .find(|r| {
                r.messages
                    .iter()
                    .any(|m| m.content.contains("BlueFalcon 数据库端口是多少"))
            })
            .expect("user prompt sent");
        assert!(
            recall_request
                .messages
                .iter()
                .any(|m| m.content.contains("5492") && m.content.contains("相关回忆")),
            "recall block injected: {:?}",
            recall_request
                .messages
                .iter()
                .map(|m| &m.content)
                .collect::<Vec<_>>()
        );

        let events: Vec<_> = std::iter::from_fn(|| event_rx.try_recv().ok()).collect();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::Consolidated { .. }))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::Recalled { .. }))
        );
    }

    #[tokio::test]
    async fn auto_digest_false_consolidates_without_llm_calls() {
        let mock = SessionMock::new(
            &[
                r#"{"action":"final","content":"第一条答复很长，包含一些事实与结论记录，用于撑开会话预算。"}"#,
                r#"{"action":"final","content":"第二条答复，继续补充更多对话内容让工作集超过目标。"}"#,
            ],
            "SHOULD NOT BE USED",
        );
        let mut options = edge_options();
        options.session.auto_digest = false;
        let shared = SharedMock::new(mock);
        let mut agent = Agent::new(shared.clone(), workspace(), options);
        agent
            .run("第一条用户输入，包含相当多的背景说明文字与具体的目标要求和约束条件，用来撑开工作集占用的 token 数量，后续我们还会围绕这个目标持续讨论实现细节与验收标准。")
            .await
            .unwrap();
        agent
            .run("第二条用户输入，继续补充更多详细的内容与额外的要求，以便工作集 token 总量超过设定的目标并触发归档整理，这里再加上一段足够长度的背景描述确保越过整理高水位线。")
            .await
            .unwrap();

        assert!(
            agent.context().summary().is_some(),
            "deterministic summary written"
        );
        assert_eq!(
            shared.digest_calls(),
            0,
            "no LLM digest calls when auto_digest is false"
        );
        assert_prompt_well_formed(&shared.requests(), agent.context().budget());
    }

    #[tokio::test]
    async fn read_observation_clamps_tokens_and_supports_query() {
        let ws = workspace();
        std::fs::write(
            ws.root().join("big.txt"),
            (1..=300)
                .map(|i| {
                    if i == 250 {
                        format!("line {i} MAGIC_NEEDLE=zebra_42")
                    } else {
                        format!("line {i} filler content here")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();

        let provider = ObsQueryProvider::default();
        let requests_handle = provider.shared();
        let mut agent = Agent::new(provider, ws, options());
        let outcome = agent.run("查找文件里的 MAGIC_NEEDLE").await.unwrap();
        assert_eq!(outcome.text, "找到了 zebra_42");

        let all_requests = requests_handle.lock().unwrap().clone();
        assert_prompt_well_formed(&all_requests, agent.context().budget());
        let requests: Vec<_> = all_requests
            .iter()
            .filter(|r| {
                !r.messages
                    .iter()
                    .any(|m| m.content.contains("会话备忘录整理器"))
            })
            .collect();
        assert!(requests.len() >= 3, "got {} main requests", requests.len());

        let tool_msg = requests[2]
            .messages
            .iter()
            .find(|m| m.content.contains("zebra_42"))
            .unwrap_or_else(|| {
                panic!(
                    "needle missing in main request 2: {:#?}",
                    requests.iter().map(|r| &r.messages).collect::<Vec<_>>()
                )
            });
        assert!(
            estimate_tokens(&tool_msg.content) < 900,
            "read_observation result must be clamped despite max_tokens=100000"
        );
        assert!(
            tool_msg.content.contains("L250") && !tool_msg.content.contains("L201: "),
            "query extraction focuses around matching line: {}",
            tool_msg.content
        );
    }

    struct SharedMock {
        inner: std::sync::Arc<SessionMock>,
    }

    impl Clone for SharedMock {
        fn clone(&self) -> Self {
            Self {
                inner: std::sync::Arc::clone(&self.inner),
            }
        }
    }

    impl SharedMock {
        fn new(inner: SessionMock) -> Self {
            Self {
                inner: std::sync::Arc::new(inner),
            }
        }
        fn requests(&self) -> Vec<CompletionRequest> {
            self.inner.requests.lock().unwrap().clone()
        }
        fn digest_calls(&self) -> usize {
            self.inner
                .digest_calls
                .load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    impl ChatProvider for SharedMock {
        fn model(&self) -> &str {
            "small-edge-model"
        }
        async fn complete(&self, request: CompletionRequest) -> Result<Completion, ProviderError> {
            self.inner.complete(request).await
        }
    }

    #[derive(Clone, Default)]
    struct ObsQueryProvider {
        requests: std::sync::Arc<Mutex<Vec<CompletionRequest>>>,
    }

    impl ObsQueryProvider {
        fn shared(&self) -> std::sync::Arc<Mutex<Vec<CompletionRequest>>> {
            std::sync::Arc::clone(&self.requests)
        }
    }

    impl ChatProvider for ObsQueryProvider {
        fn model(&self) -> &str {
            "mock"
        }

        async fn complete(&self, request: CompletionRequest) -> Result<Completion, ProviderError> {
            let is_digest = request
                .messages
                .iter()
                .any(|m| m.content.contains("会话备忘录整理器"));
            if is_digest {
                self.requests.lock().unwrap().push(request);
                return Ok(Completion {
                    text: "历史摘要".to_owned(),
                    usage: Usage::new(5, 2),
                    finish: FinishReason::Stop,
                });
            }
            let step = self
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|r| {
                    !r.messages
                        .iter()
                        .any(|m| m.content.contains("会话备忘录整理器"))
                })
                .count();
            let text = match step {
                0 => r#"{"action":"tool","name":"read_file","arguments":{"path":"big.txt","start_line":230,"max_lines":60}}"#.to_owned(),
                1 => {
                    let obs = request
                        .messages
                        .iter()
                        .rev()
                        .find_map(|m| extract_obs_id(&m.content))
                        .expect("read_file produced an observation id");
                    format!(
                        r#"{{"action":"tool","name":"read_observation","arguments":{{"id":"{obs}","query":"MAGIC_NEEDLE","max_tokens":100000}}}}"#
                    )
                }
                _ => r#"{"action":"final","content":"找到了 zebra_42"}"#.to_owned(),
            };
            self.requests.lock().unwrap().push(request);
            Ok(Completion {
                text,
                usage: Usage::new(10, 5),
                finish: FinishReason::Stop,
            })
        }
    }

    fn extract_obs_id(text: &str) -> Option<String> {
        let start = text.find("obs-")?;
        let digits: String = text[start + 4..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if digits.is_empty() {
            None
        } else {
            Some(format!("obs-{digits}"))
        }
    }
    #[tokio::test]
    async fn repair_scaffolding_never_pollutes_later_turns_or_digest() {
        let mock = SessionMock::new(
            &[
                r#"{"action":"tool","name":"read_file""#,
                r#"{"action":"final","content":"第一轮修好了"}"#,
                r#"{"action":"final","content":"第二轮正常"}"#,
                r#"{"action":"final","content":"第三轮正常"}"#,
            ],
            "- 用户目标：测试对话",
        );
        let shared = SharedMock::new(mock);
        let mut options = edge_options();
        options.session.working_set_tokens = 40;
        let mut agent = Agent::new(shared.clone(), workspace(), options);

        agent.run("第一个问题：帮我看看文件").await.unwrap();
        agent
            .run("第二个问题：继续补充很多背景文字让工作集超过高水位以便触发摘要整理归档，补充更多详细的项目上下文与约束条件说明文字内容。")
            .await
            .unwrap();
        agent
            .run("第三个问题：再补充一些完全不同的背景说明文字让工作集持续处于整理后的低水位，这里继续添加更多背景描述以便充分超过触发整理的高水位阈值。")
            .await
            .unwrap();

        assert!(
            shared.digest_calls() >= 1,
            "expected consolidation digest calls"
        );
        let requests = shared.requests();
        // Find the second turn's first main-loop request (non-digest, non-turn-1).
        let turn2_requests: Vec<_> = requests
            .iter()
            .filter(|r| {
                !r.messages
                    .iter()
                    .any(|m| m.content.contains("会话备忘录整理器"))
                    && r.messages.iter().any(|m| m.content.contains("第二个问题"))
            })
            .collect();
        assert!(!turn2_requests.is_empty());
        for req in &turn2_requests {
            let joined: String = req.messages.iter().map(|m| m.content.as_str()).collect();
            assert!(
                !joined.contains("合法的工具信封"),
                "repair nag leaked into later turn"
            );
        }
        // Digest prompts must not contain broken drafts or repair nags either.
        for req in requests.iter().filter(|r| {
            r.messages
                .iter()
                .any(|m| m.content.contains("会话备忘录整理器"))
        }) {
            let joined: String = req.messages.iter().map(|m| m.content.as_str()).collect();
            assert!(
                !joined.contains("合法的工具信封"),
                "repair nag leaked into digest"
            );
            assert!(
                !joined.contains("read_file\"")
                    || !joined.contains("name\":\"read_file\"")
                    || !joined.contains("[助手] {\"action\":\"tool\",\"name\":\"read_file\"")
            );
        }
    }

    #[tokio::test]
    async fn hysteresis_defers_post_turn_summary_until_high_watermark() {
        let mock = SessionMock::new(&[], "- 测试摘要");
        let shared = SharedMock::new(mock);
        let mut options = AgentOptions {
            budget: ContextBudget::new(2000, 200),
            session: SessionPolicy {
                working_set_tokens: 0,
                high_watermark_percent: 70,
                ..SessionPolicy::default()
            },
            ..options()
        };
        options.max_output_tokens = 128;
        let mut agent = Agent::new(shared.clone(), workspace(), options);

        // Several short turns stay well below the high watermark: zero digest
        // calls and no summary rewriting (KV-cache prefix stays warm).
        for i in 0..4 {
            agent
                .run(&format!("简短问题 {i}：今天第 {i} 次打卡"))
                .await
                .unwrap();
        }
        assert_eq!(
            shared.digest_calls(),
            0,
            "no summary churn below high watermark"
        );
        assert!(agent.context().summary().is_none());

        // Now push enough bulky content across high watermark -> one pass to low.
        for i in 0..6 {
            agent
                .run(&format!(
                    "第 {i} 轮长输入 {}",
                    "包含一些具体的项目背景、约束条件和需要记住的细节说明。".repeat(35)
                ))
                .await
                .unwrap();
        }
        assert!(
            shared.digest_calls() >= 1,
            "consolidation triggered above high watermark"
        );
        let (_high, low) = agent.watermarks();
        // After at least the final consolidation, non-pinned working set drops
        // (single giant turn groups are still never split by eviction).
        assert!(agent.context().summary().is_some());
        assert!(low < agent.context().budget().prompt_tokens());
    }

    #[tokio::test]
    async fn multi_round_tool_history_keeps_assistant_role_clean() {
        let mock = SessionMock::new(
            &[
                r#"{"action":"tool","name":"read_file","arguments":{"path":"notes.txt","max_lines":20}}"#,
                r#"{"action":"tool","name":"read_file","arguments":{"path":"notes.txt","start_line":21,"max_lines":20}}"#,
                r#"{"action":"final","content":"已读完前两段"}"#,
                r#"{"action":"tool","name":"read_file","arguments":{"path":"notes.txt","start_line":41,"max_lines":20}}"#,
                r#"{"action":"final","content":"第二轮也读完"}"#,
            ],
            "- 已读取 notes.txt (obs-0, obs-1, obs-2)",
        );
        let shared = SharedMock::new(mock);
        let mut options = edge_options();
        options.session.working_set_tokens = 120;
        let mut agent = Agent::new(shared.clone(), workspace(), options);

        agent.run("读取 notes.txt 前两段").await.unwrap();
        agent.run("继续读取 notes.txt 后面一段，并且补充说明更多细节背景以便触发上下文压缩整理归档流程").await.unwrap();

        let requests = shared.requests();
        for req in requests.iter().filter(|r| {
            !r.messages
                .iter()
                .any(|m| m.content.contains("会话备忘录整理器"))
        }) {
            for message in &req.messages {
                assert!(
                    !message.content.contains("（调用工具"),
                    "assistant prose rewrite forbidden"
                );
                if message.role == Role::Assistant && message.content.trim_start().starts_with('{')
                {
                    assert!(
                        parse_envelope(&message.content).is_some(),
                        "assistant JSON message must be a valid envelope, got: {}",
                        message.content
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn auto_recall_false_disables_push_but_recall_tool_still_works() {
        let mock = SessionMock::new(
            &[
                r#"{"action":"final","content":"记住了项目代号 CrimsonFalcon 与密钥路径 /etc/crimson/token.conf"}"#,
                r#"{"action":"final","content":"周末适合去公园散步"}"#,
                r#"{"action":"tool","name":"recall_context","arguments":{"query":"CrimsonFalcon 密钥路径","max_tokens":300}}"#,
                r#"{"action":"final","content":"路径是 /etc/crimson/token.conf"}"#,
            ],
            "- 项目代号 CrimsonFalcon；密钥路径 /etc/crimson/token.conf",
        );
        let shared = SharedMock::new(mock);
        let mut options = edge_options();
        options.session.working_set_tokens = 90;
        options.session.auto_recall = false;
        let mut agent = Agent::new(shared.clone(), workspace(), options);

        agent
            .run("请记住项目代号 CrimsonFalcon 与密钥路径 /etc/crimson/token.conf，后面讨论部署与鉴权方案时还会反复用到这组路径信息，请务必记牢。")
            .await
            .unwrap();
        agent
            .run("聊点别的：周末天气如何，适合去哪里爬山或者公园散步，顺便聊聊最近看过的一本小说和里面的故事情节，再推荐几部轻松一点的城市周边徒步路线。我们还想讨论一下下周团建的行程安排、预算分配以及交通方式选择等细节。")
            .await
            .unwrap();
        assert!(
            agent.context().summary().is_some(),
            "turn 1 archived before turn 3"
        );
        let before_turn3 = shared.requests().len();

        agent.run("CrimsonFalcon 的密钥路径在哪里？").await.unwrap();

        let requests = shared.requests();
        let turn3_main: Vec<_> = requests[before_turn3..]
            .iter()
            .filter(|r| {
                !r.messages
                    .iter()
                    .any(|m| m.content.contains("会话备忘录整理器"))
            })
            .collect();
        assert!(
            turn3_main.len() >= 2,
            "expected tool round plus final round"
        );
        assert!(
            turn3_main.iter().all(|r| !r
                .messages
                .iter()
                .any(|m| m.content.contains("【相关回忆】"))),
            "auto push recall disabled"
        );
        assert!(
            turn3_main[1]
                .messages
                .iter()
                .any(|m| m.content.contains("【工具结果：recall_context】")
                    && m.content.contains("/etc/crimson/token.conf")),
            "explicit pull tool found archived fact: {turn3_main:#?}"
        );
    }
    #[derive(Clone)]
    struct ChunkStreamProvider {
        scripts: std::sync::Arc<Mutex<VecDeque<Vec<String>>>>,
        requests: std::sync::Arc<Mutex<Vec<CompletionRequest>>>,
    }

    impl ChunkStreamProvider {
        fn new(scripts: Vec<Vec<&str>>) -> Self {
            Self {
                scripts: std::sync::Arc::new(Mutex::new(
                    scripts
                        .into_iter()
                        .map(|chunks| chunks.into_iter().map(str::to_owned).collect())
                        .collect(),
                )),
                requests: std::sync::Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl ChatProvider for ChunkStreamProvider {
        fn model(&self) -> &str {
            "stream-model"
        }

        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<crate::provider::Completion, ProviderError> {
            Ok(crate::provider::Completion {
                text: "- 流式摘要：端口 5492".to_owned(),
                usage: Usage::default(),
                finish: FinishReason::Stop,
            })
        }

        async fn complete_stream(
            &self,
            request: CompletionRequest,
        ) -> Result<crate::provider::CompletionStream, ProviderError> {
            self.requests.lock().unwrap().push(request);
            let chunks = self
                .scripts
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| vec![r#"{"action":"final","content":"兜底"}"#.to_owned()]);
            let (tx, rx) = tokio::sync::mpsc::channel(chunks.len() + 2);
            for chunk in chunks {
                let _ = tx.send(Ok(StreamEvent::Text(chunk))).await;
            }
            let _ = tx
                .send(Ok(StreamEvent::Finished {
                    usage: Usage::new(20, 5),
                    finish: FinishReason::Stop,
                }))
                .await;
            drop(tx);
            Ok(crate::provider::CompletionStream::from_receiver(rx))
        }
    }

    #[tokio::test]
    async fn streaming_agent_emits_only_answer_text_across_tool_rounds() {
        // UTF-8 safe chunks at irregular boundaries, splitting keys and escapes.
        let raw_final = r#"{"action":"final","content":"答案是 5492\n含引号 \"hi\""}"#;
        let mut script = Vec::new();
        let mut prev = 0;
        for step in (1..raw_final.len()).step_by(7) {
            if raw_final.is_char_boundary(step) && step > prev {
                script.push(&raw_final[prev..step]);
                prev = step;
            }
        }
        if prev < raw_final.len() {
            script.push(&raw_final[prev..]);
        }
        let provider = ChunkStreamProvider::new(vec![
            vec![
                r#"{"action":"tool","name":"read_file","#,
                r#"arguments":{"path":"notes.txt","max_lines":3}}"#,
            ],
            script,
        ]);
        let requests_handle = provider.requests.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut options = options();
        options.stream_tokens = true;
        let mut agent = Agent::new(provider, workspace(), options).with_events(tx);
        let outcome = agent.run("读一下 notes.txt").await.unwrap();
        assert_eq!(outcome.text, "答案是 5492\n含引号 \"hi\"");

        let mut streamed = String::new();
        while let Ok(event) = rx.try_recv() {
            if let AgentEvent::TokenDelta { text } = event {
                assert!(!text.contains("{\"action\""), "raw envelope leaked: {text}");
                streamed.push_str(&text);
            }
        }
        assert_eq!(
            streamed, outcome.text,
            "streamed deltas must match final answer"
        );

        // Non-final context assistant message stored clean text (no wrapper).
        let assistant_texts: Vec<String> = agent
            .context()
            .segments()
            .filter(|s| s.kind == SegmentKind::Assistant)
            .map(|s| s.text.clone())
            .collect();
        assert!(assistant_texts.contains(&outcome.text));

        // Next turn history replays clean answer text.
        agent.run("再确认一下").await.unwrap();
        let req2 = requests_handle.lock().unwrap().last().unwrap().clone();
        assert!(
            req2.messages
                .iter()
                .any(|m| m.role == Role::Assistant && m.content == outcome.text)
        );
    }

    #[tokio::test]
    async fn plain_chat_profile_streams_plain_text_and_enforces_policy() {
        let provider =
            ChunkStreamProvider::new(vec![vec!["好的，", "这是直接回答，", "不带 JSON。"]]);
        let requests_handle = provider.requests.clone();
        let profile = AgentProfile {
            system_prompt: "你是简洁助手".to_owned(),
            max_tool_rounds: 0,
            ..AgentProfile::fallback()
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut opts_plain = options();
        opts_plain.apply_profile(&profile);
        opts_plain.stream_tokens = true;
        assert!(opts_plain.plain_chat);
        let mut agent = Agent::new(provider, workspace(), opts_plain).with_events(tx);
        let outcome = agent.run("打个招呼").await.unwrap();
        assert_eq!(outcome.text, "好的，这是直接回答，不带 JSON。");
        let mut streamed = String::new();
        while let Ok(event) = rx.try_recv() {
            if let AgentEvent::TokenDelta { text } = event {
                streamed.push_str(&text);
            }
        }
        assert_eq!(streamed, outcome.text);
        {
            let reqs = requests_handle.lock().unwrap();
            let system_msg = &reqs[0].messages[0].content;
            assert!(system_msg.contains("你是简洁助手"));
            assert!(
                !system_msg.contains("工具调用协议"),
                "plain chat omits tool protocol"
            );
        }

        // Policy blocks disallowed tools when tools are enabled.
        let provider = ChunkStreamProvider::new(vec![
            vec![r#"{"action":"tool","name":"read_file","arguments":{"path":"notes.txt"}}"#],
            vec![r#"{"action":"final","content":"改用直接回答"}"#],
        ]);
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        let mut opts = options();
        opts.tool_policy = ToolPolicy::new(vec!["search_file".to_owned()], Vec::new());
        opts.stream_tokens = true;
        let mut agent = Agent::new(provider, workspace(), opts).with_events(tx2);
        let outcome = agent.run("读文件").await.unwrap();
        assert_eq!(outcome.text, "改用直接回答");
        let mut tool_ok = None;
        while let Ok(event) = rx2.try_recv() {
            if let AgentEvent::ToolFinished { ok, .. } = event {
                tool_ok = Some(ok);
            }
        }
        assert_eq!(tool_ok, Some(false), "denied tool must fail policy check");
    }

    #[tokio::test]
    async fn length_truncated_final_envelope_returns_streamed_text_without_repair() {
        struct TruncatedFinalProvider {
            requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        }
        impl ChatProvider for TruncatedFinalProvider {
            fn model(&self) -> &str {
                "trunc-model"
            }
            async fn complete(
                &self,
                _request: CompletionRequest,
            ) -> Result<crate::provider::Completion, ProviderError> {
                unreachable!("streaming turn uses complete_stream")
            }
            async fn complete_stream(
                &self,
                _request: CompletionRequest,
            ) -> Result<crate::provider::CompletionStream, ProviderError> {
                self.requests
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (tx, rx) = mpsc::channel(8);
                for chunk in [
                    r#"{"action":"final","content":"当前项目"#,
                    r#"。\n根目录包含 "#,
                ] {
                    let _ = tx.send(Ok(StreamEvent::Text(chunk.to_owned()))).await;
                }
                let _ = tx
                    .send(Ok(StreamEvent::Finished {
                        usage: Usage::new(10, 32),
                        finish: FinishReason::Length,
                    }))
                    .await;
                drop(tx);
                Ok(crate::provider::CompletionStream::from_receiver(rx))
            }
        }

        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider = TruncatedFinalProvider {
            requests: requests.clone(),
        };
        let mut opts = options();
        opts.stream_tokens = true;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(provider, workspace(), opts).with_events(tx);
        let outcome = agent.run("分析项目").await.unwrap();
        assert_eq!(outcome.text, "当前项目。\n根目录包含 ");
        assert_eq!(outcome.finish, FinishReason::Length);

        let mut streamed = String::new();
        while let Ok(event) = rx.try_recv() {
            if let AgentEvent::TokenDelta { text } = event {
                streamed.push_str(&text);
            }
        }
        assert_eq!(streamed, outcome.text);
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn restore_history_rehydrates_context_for_next_turn() {
        let provider =
            MockProvider::with(vec![reply(r#"{"action":"final","content":"继续话题"}"#)]);
        let mut agent = Agent::new(provider, workspace(), options());
        agent.restore_history(&[
            Message::user("项目代号是 BlueFalcon"),
            Message::assistant("记住了，代号 BlueFalcon"),
            Message::user("端口是多少"),
            Message::assistant("端口是 5492"),
        ]);
        assert_eq!(agent.context().current_turn(), 2, "two restored user turns");
        agent.run("代号是什么？").await.unwrap();
        let requests = agent.provider.requests();
        let last = requests.last().unwrap();
        let contents: Vec<&str> = last.messages.iter().map(|m| m.content.as_str()).collect();
        assert!(contents.iter().any(|c| c.contains("BlueFalcon")));
        assert!(contents.iter().any(|c| c.contains("代号是什么？")));
        // Two complete prior turns + current turn = 3 user questions in prompt.
        let user_count = last
            .messages
            .iter()
            .filter(|m| m.role == Role::User && !m.content.starts_with('【'))
            .count();
        assert_eq!(user_count, 3, "restored turns stay in place");
    }

    #[tokio::test]
    async fn authorized_edit_file_modifies_workspace_and_stores_small_receipt() {
        let ws = workspace();
        std::fs::write(ws.root().join("cfg.txt"), "port = 8080\nhost = localhost\n").unwrap();
        let provider = MockProvider::with(vec![
            reply(
                r#"{"action":"tool","name":"edit_file","arguments":{"file_path":"cfg.txt","old_string":"port = 8080","new_string":"port = 9090"}}"#,
            ),
            reply(r#"{"action":"final","content":"已把端口改成 9090"}"#),
        ]);
        let mut opts = options();
        opts.tool_policy =
            ToolPolicy::new(vec!["read_file".into(), "edit_file".into()], Vec::new());
        opts.max_rounds = 3;
        let mut agent = Agent::new(provider, ws, opts);
        let outcome = agent.run("把 cfg.txt 的端口改为 9090").await.unwrap();
        assert_eq!(outcome.text, "已把端口改成 9090");
        assert_eq!(
            std::fs::read_to_string(agent.workspace().root().join("cfg.txt")).unwrap(),
            "port = 9090\nhost = localhost\n"
        );
        let obs: Vec<_> = agent.context().observations().iter().collect();
        assert_eq!(obs.len(), 1);
        assert!(
            obs[0].text.len() < 600,
            "receipt must stay small: {}",
            obs[0].text
        );
    }

    #[tokio::test]
    async fn write_file_is_not_even_advertised_without_permission() {
        let ws = workspace();
        let provider = MockProvider::with(vec![
            reply(
                r#"{"action":"tool","name":"write_file","arguments":{"path":"evil.txt","content":"bad"}}"#,
            ),
            reply(r#"{"action":"final","content":"无法写入"}"#),
        ]);
        let mut opts = options();
        opts.max_rounds = 3;
        let mut agent = Agent::new(provider, ws, opts);
        agent.run("写个文件").await.unwrap();
        assert!(!agent.workspace().root().join("evil.txt").exists());
        let reqs = agent.provider_mut().requests();
        let system = &reqs[0].messages[0].content;
        assert!(!system.contains("write_file"), "{system}");
        assert!(!system.contains("edit_file"), "{system}");
    }

    #[tokio::test]
    async fn write_file_advertised_and_system_rules_added_when_allowed() {
        let ws = workspace();
        let provider = MockProvider::with(vec![
            reply(
                r#"{"action":"tool","name":"write_file","arguments":{"path":"a/b.txt","content":""}}"#,
            ),
            reply(r#"{"action":"final","content":"空文件已建"}"#),
        ]);
        let mut opts = options();
        opts.tool_policy = ToolPolicy::new(vec!["write_file".into()], Vec::new());
        opts.max_rounds = 3;
        let mut agent = Agent::new(provider, ws, opts);
        let outcome = agent.run("建空文件 a/b.txt").await.unwrap();
        assert_eq!(outcome.text, "空文件已建");
        assert!(agent.workspace().root().join("a/b.txt").exists());
        let reqs = agent.provider_mut().requests();
        let system = &reqs[0].messages[0].content;
        assert!(system.contains("write_file("), "{system}");
        assert!(system.contains("edit_file"), "{system}"); // rule 4 mentions edit_file
        assert!(!system.contains("read_file("), "{system}"); // only allowed specs listed
    }

    #[tokio::test]
    async fn length_truncated_file_json_gets_split_file_repair_hint() {
        let mut truncated = reply(
            r#"{"action":"tool","name":"write_file","arguments":{"path":"a.txt","content":"一长串"#,
        );
        truncated.finish = FinishReason::Length;
        let provider = MockProvider::with(vec![
            truncated,
            reply(r#"{"action":"final","content":"分段写好了"}"#),
        ]);
        let mut opts = options();
        opts.tool_policy = ToolPolicy::new(vec!["write_file".into()], Vec::new());
        opts.max_rounds = 3;
        let mut agent = Agent::new(provider, workspace(), opts);
        let outcome = agent.run("写长文件").await.unwrap();
        assert_eq!(outcome.text, "分段写好了");
        let reqs = agent.provider_mut().requests();
        assert_eq!(reqs.len(), 2);
        let second_prompt = reqs[1]
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            second_prompt.contains("输出长度上限被截断"),
            "{second_prompt}"
        );
        assert!(second_prompt.contains("append=true"), "{second_prompt}");
    }

    #[tokio::test]
    async fn finalize_after_tools_executes_last_tool_and_never_returns_empty_text() {
        let ws = workspace();
        let provider = MockProvider::with(vec![
            reply(
                r#"{"action":"tool","name":"write_file","arguments":{"path":"out.txt","content":"hello"}}"#,
            ),
            reply(r#"{"action":"tool","name":"read_file","arguments":{"path":"out.txt"}}"#),
            reply(r#"{"action":"final","content":"文件已写好并确认内容为 hello"}"#),
        ]);
        let mut opts = options();
        opts.tool_policy =
            ToolPolicy::new(vec!["write_file".into(), "read_file".into()], Vec::new());
        opts.max_rounds = 2;
        opts.finalize_after_tools = true;
        let mut agent = Agent::new(provider, ws, opts);
        let outcome = agent.run("写文件并读回验证").await.unwrap();
        assert_eq!(outcome.text, "文件已写好并确认内容为 hello");
        assert_eq!(
            std::fs::read_to_string(agent.workspace().root().join("out.txt")).unwrap(),
            "hello"
        );
        // Fallback also stays non-empty when the summary model still emits a tool call.
        let provider2 = MockProvider::with(vec![
            reply(
                r#"{"action":"tool","name":"write_file","arguments":{"path":"x.txt","content":"1"}}"#,
            ),
            reply(r#"{"action":"tool","name":"read_file","arguments":{"path":"x.txt"}}"#),
        ]);
        let mut opts2 = options();
        opts2.tool_policy = ToolPolicy::new(vec!["write_file".into()], Vec::new());
        opts2.max_rounds = 1;
        opts2.finalize_after_tools = true;
        let mut agent2 = Agent::new(provider2, workspace(), opts2);
        let outcome2 = agent2.run("写文件").await.unwrap();
        assert!(
            !outcome2.text.trim().is_empty(),
            "fallback text must not be empty"
        );
    }

    #[tokio::test]
    async fn list_tree_is_default_on_and_delete_file_never_passes_wildcard() {
        let ws = workspace();
        std::fs::create_dir_all(ws.root().join("docs")).unwrap();
        let provider = MockProvider::with(vec![
            reply(r#"{"action":"tool","name":"list_tree","arguments":{"path":""}}"#),
            reply(r#"{"action":"tool","name":"delete_file","arguments":{"path":"notes.txt"}}"#),
            reply(r#"{"action":"final","content":"删除被拒绝"}"#),
        ]);
        let mut opts = options();
        opts.tool_policy = ToolPolicy::new(vec!["*".into()], Vec::new());
        opts.session.auto_digest = false;
        opts.max_rounds = 4;
        let mut agent = Agent::new(provider, ws, opts);
        let outcome = agent.run("先看目录树再删掉 notes.txt").await.unwrap();
        assert_eq!(outcome.text, "删除被拒绝");
        assert!(agent.workspace().root().join("notes.txt").exists());
        let obs: Vec<_> = agent.context().observations().iter().collect();
        assert_eq!(obs.len(), 2);
        assert!(obs[0].text.contains("docs/"), "{}", obs[0].text);
        assert!(obs[1].text.contains("工具策略禁用"), "{}", obs[1].text);
    }

    #[tokio::test]
    async fn workspace_agents_md_rules_are_injected_into_pinned_system_prompt() {
        let root = std::env::temp_dir().join(format!(
            "bicycle-agents-md-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut config = crate::workspace::WorkspaceConfig::default();
        config.ignore_patterns.push("*.secret".to_owned());
        let ws = crate::workspace::Workspace::open_with_config(&root, config).unwrap();
        std::fs::write(
            ws.root().join("AGENTS.md"),
            "# 项目约定\n所有回答必须使用简体中文，回复结尾附上文件名。\n",
        )
        .unwrap();
        let ws = crate::workspace::Workspace::open(ws.root()).unwrap();
        assert!(ws.is_ignored("notes.secret"));
        assert!(!ws.is_ignored("notes.txt"));

        let provider = MockProvider::with(vec![reply("好的")]);
        let mut opts = options();
        opts.plain_chat = true;
        opts.system_prompt = "你是助手".to_owned();
        let mut agent = Agent::new(provider, ws, opts);
        agent.run("你好").await.unwrap();
        let reqs = agent.provider_mut().requests();
        let sys = &reqs[0].messages[0].content;
        assert!(sys.contains("你是助手"), "{sys}");
        assert!(sys.contains("工作区规则"), "{sys}");
        assert!(sys.contains("所有回答必须使用简体中文"), "{sys}");
    }
}
