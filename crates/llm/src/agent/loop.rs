//! The budgeted agent loop.
//!
//! One turn is: fit the working set, ask the provider, either answer or run one
//! tool, append a bounded result, and repeat. Long inputs and evicted history
//! are compressed with hierarchical map-reduce before they reach the model.

use std::{future::Future, time::Instant};

use serde::Serialize;
use serde_json::Value;
use tokio::sync::mpsc;
use tracing::warn;

use crate::{
    context::{
        ContextBudget, ContextManager, PreparedContext, Segment, SegmentKind, estimate_tokens,
        split_text, truncate_to_tokens,
    },
    provider::{ChatProvider, CompletionRequest, FinishReason, Message, ProviderError, Usage},
    workspace::{Workspace, WorkspaceError},
};

use super::tools::{
    Envelope, ToolChoice, ToolSpec, builtin_tool_specs, parse_envelope, protocol_prompt,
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
    ToolStarted {
        name: String,
        arguments: Value,
    },
    ToolFinished {
        name: String,
        ok: bool,
        output: String,
    },
    Compacted {
        evicted: usize,
        summary_tokens: usize,
    },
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
    tools: T,
    events: Option<mpsc::UnboundedSender<AgentEvent>>,
}

impl<P: ChatProvider> Agent<P, NoTools> {
    pub fn new(provider: P, workspace: Workspace, options: AgentOptions) -> Self {
        Self::with_tools(provider, workspace, options, NoTools)
    }
}

impl<P: ChatProvider, T: Toolset> Agent<P, T> {
    /// Build an agent with extra embedder tools.
    pub fn with_tools(provider: P, workspace: Workspace, options: AgentOptions, tools: T) -> Self {
        let mut specs = builtin_tool_specs();
        specs.extend(tools.specs());
        let mut context = ContextManager::new(options.budget);
        let mut system = options.system_prompt.trim().to_owned();
        if !system.is_empty() {
            system.push_str("\n\n");
        }
        system.push_str(&protocol_prompt(&specs));
        context.push_pinned(SegmentKind::System, system);
        Self {
            provider,
            workspace,
            context,
            options,
            tools,
            events: None,
        }
    }

    pub fn with_events(mut self, events: mpsc::UnboundedSender<AgentEvent>) -> Self {
        self.events = Some(events);
        self
    }

    pub fn context(&self) -> &ContextManager {
        &self.context
    }

    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    pub fn options(&self) -> &AgentOptions {
        &self.options
    }

    /// Run one user turn until the model answers or the tool-round budget ends.
    pub async fn run(&mut self, input: &str) -> Result<AgentOutcome, AgentError> {
        if self.provider.model().trim().is_empty() {
            return Err(AgentError::MissingModel);
        }
        if self.context.budget().prompt_tokens() == 0 {
            return Err(AgentError::ContextTooSmall);
        }
        let mut usage = self.ingest_input(input).await?;
        let max_rounds = self.options.max_rounds.max(1);
        let mut repairs = 0usize;

        for round in 0..max_rounds {
            let prepared = self.prepare_for_turn(&mut usage).await;
            let mut messages = prepared.messages;
            if let Some(overflow) = prepared.overflow {
                let id = self.context.store_observation(overflow.text);
                messages.push(Message::system(format!(
                    "（上一条输入过长已被截断，完整内容保存在 {id}，可用 read_observation 读取）"
                )));
            }
            self.emit(AgentEvent::TurnStarted { round });
            let request = self.request(messages, self.options.max_output_tokens);
            let completion = self.provider.complete(request).await?;
            usage.add(completion.usage);
            let reply = completion.text.trim().to_owned();

            match parse_envelope(&reply) {
                Some(Envelope::Final(content)) => {
                    self.context.push(SegmentKind::Assistant, reply);
                    return Ok(AgentOutcome {
                        text: content,
                        tool_calls: None,
                        usage,
                        finish: FinishReason::Stop,
                        rounds: round + 1,
                    });
                }
                Some(Envelope::ToolCall { name, arguments }) => {
                    if round + 1 == max_rounds {
                        return Ok(AgentOutcome {
                            text: String::new(),
                            tool_calls: Some(vec![ToolCall { name, arguments }]),
                            usage,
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
                    let result = self.execute_tool(&name, &arguments).await;
                    let ok = result.is_ok();
                    let output = match result {
                        Ok(output) => output,
                        Err(err) => format!("工具执行失败：{err}"),
                    };
                    let (_observation, preview) = self.context.record_tool_output(&name, &output);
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
                    if repairs < self.options.max_repairs
                        && round + 1 < max_rounds
                        && looks_like_envelope(&reply)
                    {
                        repairs += 1;
                        self.context.push(SegmentKind::Assistant, reply);
                        self.context.push(
                            SegmentKind::User,
                            "上一条回复不是合法的工具信封。请只输出一个紧凑 JSON 对象，二选一：\
                             {\"action\":\"tool\",\"name\":\"<工具名>\",\"arguments\":{...}} 或 \
                             {\"action\":\"final\",\"content\":\"<回答>\"}。不要 Markdown，不要解释。",
                        );
                        continue;
                    }
                    self.context.push(SegmentKind::Assistant, reply.clone());
                    return Ok(AgentOutcome {
                        text: reply,
                        tool_calls: None,
                        usage,
                        finish: completion.finish,
                        rounds: round + 1,
                    });
                }
            }
        }
        unreachable!("the loop returns on its last round")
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

    /// Fit the context, summarizing evicted history first.
    async fn prepare_for_turn(&mut self, usage: &mut Usage) -> PreparedContext {
        for _ in 0..3 {
            let prepared = self.context.prepare();
            if prepared.evicted.is_empty() {
                return prepared;
            }
            let compact_usage = self.compact(prepared.evicted).await;
            usage.add(compact_usage);
        }
        self.context.prepare()
    }

    /// Fold evicted segments (and the previous summary) into one new summary.
    async fn compact(&mut self, evicted: Vec<Segment>) -> Usage {
        let old = self.context.summary().unwrap_or_default().to_owned();
        let mut material = String::new();
        if !old.is_empty() {
            material.push_str("已有摘要：\n");
            material.push_str(&old);
            material.push_str("\n\n");
        }
        for segment in &evicted {
            material.push_str(&format!("[{:?}] {}\n", segment.kind, segment.text));
        }
        let map_prompt = "压缩下面这段历史。保留：用户目标、约束、已确认事实、文件名/行号、\
                          工具结论、未解决问题。删除寒暄、重复和失败的重试。";
        let merge_prompt = "合并这些历史摘录，保留同样的事实，去重。";
        let final_prompt = "输出一段不超过 200 字的中文摘要，只写对后续任务有用的事实，不要编造。";
        let outcome = self
            .hierarchical(&material, map_prompt, merge_prompt, final_prompt, 256)
            .await;
        let (summary, usage) = match outcome {
            Ok(outcome) => {
                let mut summary = outcome.text;
                if outcome.truncated {
                    summary.push_str("\n（更早的历史因长度上限未完全纳入摘要）");
                }
                (summary, outcome.usage)
            }
            Err(err) => {
                warn!(%err, "context compaction failed; using a deterministic fallback");
                (fallback_summary(&old, &evicted), Usage::default())
            }
        };
        self.context.set_summary(&summary);
        self.emit(AgentEvent::Compacted {
            evicted: evicted.len(),
            summary_tokens: estimate_tokens(&summary),
        });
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
        let max_chars = (budget / 2).max(256);
        let mut chunks = split_text(material, max_chars, max_chars / 10);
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

        loop {
            let joined = notes.join("\n\n");
            if notes.len() <= 1 || estimate_tokens(&joined) <= budget / 2 {
                break;
            }
            let groups = pack_notes(&notes, (budget / 2).max(128));
            if groups.len() >= notes.len() {
                break;
            }
            let mut merged = Vec::with_capacity(groups.len());
            for group in groups {
                let prompt = format!(
                    "{merge_prompt}\n\n{}",
                    truncate_to_tokens(&group.join("\n\n"), budget / 2)
                );
                let (text, call_usage) =
                    self.complete_once(vec![Message::user(prompt)], 192).await?;
                usage.add(call_usage);
                merged.push(text);
            }
            notes = merged;
        }

        let notes = truncate_to_tokens(&notes.join("\n\n"), budget / 2);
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

    async fn complete_once(
        &self,
        messages: Vec<Message>,
        max_tokens: u32,
    ) -> Result<(String, Usage), AgentError> {
        let completion = self
            .provider
            .complete(self.request(messages, max_tokens))
            .await?;
        Ok((completion.text, completion.usage))
    }

    fn request(&self, messages: Vec<Message>, max_tokens: u32) -> CompletionRequest {
        CompletionRequest {
            model: self.provider.model().to_owned(),
            messages,
            max_tokens: max_tokens.max(1),
            temperature: self.options.temperature,
            stop: Vec::new(),
        }
    }

    async fn execute_tool(&mut self, name: &str, arguments: &Value) -> Result<String, ToolError> {
        match name {
            "outline_file" => {
                let path = required_str(name, arguments, "path")?;
                let outline = self.workspace.outline(path)?;
                Ok(pretty(&outline))
            }
            "search_file" => {
                let path = required_str(name, arguments, "path")?;
                let query = required_str(name, arguments, "query")?;
                let max_hits = optional_usize(name, arguments, "max_hits")?;
                let hits = self.workspace.search(path, query, max_hits)?;
                Ok(pretty(&hits))
            }
            "read_file" => {
                let path = required_str(name, arguments, "path")?;
                let start_line = optional_usize(name, arguments, "start_line")?;
                let max_lines = optional_usize(name, arguments, "max_lines")?;
                let window = self
                    .workspace
                    .read_window(path, start_line, max_lines, None)?;
                Ok(pretty(&window))
            }
            "list_dir" => {
                let path = arguments.get("path").and_then(Value::as_str).unwrap_or("");
                let entries = self.workspace.list_dir(path)?;
                Ok(pretty(&entries))
            }
            "read_observation" => {
                let id = required_str(name, arguments, "id")?;
                let max_tokens = optional_usize(name, arguments, "max_tokens")?.unwrap_or(1024);
                let text = self
                    .context
                    .observation(id)
                    .ok_or_else(|| ToolError::ObservationNotFound(id.to_owned()))?;
                Ok(truncate_to_tokens(text, max_tokens))
            }
            other => self.tools.execute(other, arguments).await,
        }
    }

    fn emit(&self, event: AgentEvent) {
        if let Some(events) = &self.events {
            let _ = events.send(event);
        }
    }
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

fn pretty<T: Serialize>(value: &T) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|err| format!("serialization error: {err}"))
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
    for segment in evicted {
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
}
