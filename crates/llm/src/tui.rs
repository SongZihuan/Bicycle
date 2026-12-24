//! Interactive terminal UI for `bicycle-llm` built with ratatui.
//!
//! A background worker owns the `Agent` so multi-turn context and MCP
//! connections survive across prompts. The UI task only talks to the worker
//! over channels and never blocks on model or tool I/O.

use std::{
    io,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Context;
use bicycle_llm::{
    Agent, AgentEvent, AgentOutcome, FinishReason, HttpProvider, ProviderKind, RuntimeConfig,
    Workspace,
    mcp::{McpManager, McpTools},
};
use crossterm::{
    cursor,
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
    },
    execute,
};
use ratatui::{
    DefaultTerminal, Frame,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Wrap},
};
use ratatui_textarea::{CursorMove, TextArea, WrapMode};
use tokio::sync::mpsc;
use tokio_stream::StreamExt;

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SPINNER_INTERVAL: Duration = Duration::from_millis(120);
const SCROLL_STEP: usize = 3;
const MAX_TOOL_OUTPUT_LINES: usize = 8;
const MAX_ARG_CHARS: usize = 160;
const MAX_INPUT_LINES: u16 = 8;

const HELP_TEXT: &str = "\
快捷键：
  Enter                      发送消息
  Shift+Enter / Alt+Enter / Ctrl+J  换行
  Esc                        取消正在生成的回答；空闲时清空输入框
  ↑ / ↓（光标在首/末行时）     翻阅历史输入
  PageUp / PageDown / 鼠标滚轮  滚动对话记录
  Ctrl+C                     退出

命令：
  /help        显示本帮助
  /clear       清空对话并重置上下文（保留 MCP 连接）
  /init        扫描当前工作区并生成 AGENTS.md 规则文件
  /init force  已有自定义 AGENTS.md 时重新生成并覆盖
  /quit        退出（输入 exit / quit / :q 也可退出）";

enum WorkerCmd {
    Prompt(String),
    Init { command: String, force: bool },
    Reset,
}

enum UiMsg {
    Agent(AgentEvent),
    Finished(Result<AgentOutcome, String>),
    ContextUsage(usize, usize),
    Cancelled,
}

#[derive(Debug)]
enum Entry {
    User(String),
    Assistant(String),
    Tool {
        name: String,
        arguments: String,
        output: Option<String>,
        ok: bool,
    },
    Notice(String),
    Error(String),
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        execute!(
            io::stdout(),
            EnableMouseCapture,
            EnableBracketedPaste,
            cursor::Show
        )?;
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            DisableMouseCapture,
            DisableBracketedPaste,
            cursor::Show
        );
        ratatui::restore();
    }
}

pub async fn run(config: RuntimeConfig, initial_prompt: Option<String>) -> anyhow::Result<()> {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<WorkerCmd>();
    let (cancel_tx, cancel_rx) = mpsc::unbounded_channel::<()>();
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<UiMsg>();
    let (agent_tx, mut agent_rx) = mpsc::unbounded_channel::<AgentEvent>();

    // Forward AgentEvent into the same channel as worker completion messages.
    let forward_ui_tx = ui_tx.clone();
    tokio::spawn(async move {
        while let Some(event) = agent_rx.recv().await {
            if forward_ui_tx.send(UiMsg::Agent(event)).is_err() {
                break;
            }
        }
    });

    let worker = tokio::spawn(run_worker(
        config.clone(),
        cmd_rx,
        cancel_rx,
        agent_tx,
        ui_tx,
    ));
    let mut terminal: DefaultTerminal = ratatui::try_init()?;
    let guard = TerminalGuard::enter()?;

    let result = run_event_loop(
        &mut terminal,
        App::new(config, cmd_tx, cancel_tx),
        &mut ui_rx,
        initial_prompt,
    )
    .await;

    drop(guard);
    worker.abort();
    result
}

async fn run_worker(
    config: RuntimeConfig,
    mut cmd_rx: mpsc::UnboundedReceiver<WorkerCmd>,
    mut cancel_rx: mpsc::UnboundedReceiver<()>,
    agent_tx: mpsc::UnboundedSender<AgentEvent>,
    ui_tx: mpsc::UnboundedSender<UiMsg>,
) {
    let mcp_tools = McpTools::new(Arc::new(McpManager::connect(&config.mcp).await));

    let make_agent = || -> anyhow::Result<Agent<HttpProvider, McpTools>> {
        let provider =
            HttpProvider::new(config.provider.clone()).context("创建 HTTP provider 失败")?;
        let workspace = Workspace::open(config.workspace.clone()).context("打开工作目录失败")?;
        Ok(
            Agent::with_tools(provider, workspace, config.agent.clone(), mcp_tools.clone())
                .with_events(agent_tx.clone()),
        )
    };

    let mut agent = match make_agent() {
        Ok(agent) => agent,
        Err(err) => {
            let _ = ui_tx.send(UiMsg::Finished(Err(format!("{err:#}"))));
            return;
        }
    };

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            WorkerCmd::Reset => match make_agent() {
                Ok(fresh) => agent = fresh,
                Err(err) => {
                    let _ = ui_tx.send(UiMsg::Finished(Err(format!("重置会话失败：{err:#}"))));
                }
            },
            WorkerCmd::Init { command, force } => {
                let result = tokio::select! {
                    res = agent.init_agents_md(&command, force) => Some(res),
                    _ = cancel_rx.recv() => None,
                };
                let prompt_budget = agent.context().budget().prompt_tokens();
                let prompt_tokens = agent.context().last_prompt_tokens();
                let msg = match result {
                    Some(Ok(report)) => UiMsg::Finished(Ok(AgentOutcome {
                        text: report.text,
                        tool_calls: None,
                        usage: report.usage,
                        finish: FinishReason::Stop,
                        rounds: 1,
                    })),
                    Some(Err(err)) => UiMsg::Finished(Err(err)),
                    None => UiMsg::Cancelled,
                };
                if ui_tx
                    .send(UiMsg::ContextUsage(prompt_tokens, prompt_budget))
                    .is_err()
                    || ui_tx.send(msg).is_err()
                {
                    break;
                }
            }
            WorkerCmd::Prompt(text) => {
                let result = tokio::select! {
                    res = agent.run(&text) => Some(res.map_err(|err| err.to_string())),
                    _ = cancel_rx.recv() => None,
                };
                let prompt_budget = agent.context().budget().prompt_tokens();
                let prompt_tokens = agent.context().last_prompt_tokens();
                let msg = match result {
                    Some(outcome) => UiMsg::Finished(outcome),
                    None => UiMsg::Cancelled,
                };
                if ui_tx
                    .send(UiMsg::ContextUsage(prompt_tokens, prompt_budget))
                    .is_err()
                    || ui_tx.send(msg).is_err()
                {
                    break;
                }
            }
        }
    }
}

async fn run_event_loop(
    terminal: &mut DefaultTerminal,
    mut app: App,
    ui_rx: &mut mpsc::UnboundedReceiver<UiMsg>,
    initial_prompt: Option<String>,
) -> anyhow::Result<()> {
    if let Some(prompt) = initial_prompt {
        app.submit_text(prompt);
    }

    let mut term_events = EventStream::new();
    let mut spinner = tokio::time::interval(SPINNER_INTERVAL);
    let mut ui_open = true;

    loop {
        terminal.draw(|frame| app.render(frame))?;
        if app.should_quit {
            break;
        }

        tokio::select! {
            ev = term_events.next() => match ev {
                Some(Ok(event)) => app.handle_terminal_event(event),
                Some(Err(err)) => return Err(err.into()),
                None => break,
            },
            msg = ui_rx.recv(), if ui_open => match msg {
                Some(first) => {
                    app.apply(first);
                    while let Ok(next) = ui_rx.try_recv() {
                        app.apply(next);
                    }
                }
                None => {
                    ui_open = false;
                    app.busy = false;
                    app.push_notice("后台 agent 已退出");
                }
            },
            _ = spinner.tick(), if app.busy => {}
        }
    }
    Ok(())
}

struct App {
    config: RuntimeConfig,
    cmd_tx: mpsc::UnboundedSender<WorkerCmd>,
    cancel_tx: mpsc::UnboundedSender<()>,
    entries: Vec<Entry>,
    textarea: TextArea<'static>,
    history: Vec<String>,
    history_pos: Option<usize>,
    draft: String,
    busy: bool,
    status: String,
    turn_started: Option<Instant>,
    last_prompt_tokens: usize,
    prompt_budget: usize,
    scroll: usize,
    follow: bool,
    max_scroll: usize,
    page_height: usize,
    should_quit: bool,
}

fn textarea_with(text: &str) -> TextArea<'static> {
    let mut textarea = TextArea::new(text.split('\n').map(str::to_owned).collect());
    textarea.set_block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray))
            .title(" 输入 (Enter 发送 · Shift+Enter 换行) "),
    );
    textarea.set_placeholder_text("输入消息，输入 /help 查看快捷键与命令…");
    textarea.set_wrap_mode(WrapMode::WordOrGlyph);
    textarea.set_cursor_line_style(Style::default());
    textarea.remove_line_number();
    textarea
}

impl App {
    fn new(
        config: RuntimeConfig,
        cmd_tx: mpsc::UnboundedSender<WorkerCmd>,
        cancel_tx: mpsc::UnboundedSender<()>,
    ) -> Self {
        let prompt_budget = config.agent.budget.prompt_tokens();
        Self {
            config,
            cmd_tx,
            cancel_tx,
            entries: Vec::new(),
            textarea: textarea_with(""),
            history: Vec::new(),
            history_pos: None,
            draft: String::new(),
            busy: false,
            status: "就绪".to_owned(),
            turn_started: None,
            last_prompt_tokens: 0,
            prompt_budget,
            scroll: 0,
            follow: true,
            max_scroll: 0,
            page_height: 10,
            should_quit: false,
        }
    }

    fn input_text(&self) -> String {
        self.textarea.lines().join("\n")
    }

    fn replace_input(&mut self, text: &str) {
        self.textarea = textarea_with(text);
        self.textarea.move_cursor(CursorMove::Bottom);
        self.textarea.move_cursor(CursorMove::End);
    }

    fn push_notice(&mut self, text: impl Into<String>) {
        self.entries.push(Entry::Notice(text.into()));
    }

    fn submit(&mut self) {
        let text = self.input_text();
        if !text.trim().is_empty() {
            self.submit_text(text);
        }
    }

    fn submit_text(&mut self, text: String) {
        let trimmed = text.trim();
        match trimmed {
            "/quit" | "/exit" | "quit" | "exit" | ":q" => {
                self.should_quit = true;
                return;
            }
            "/help" => {
                self.push_notice(HELP_TEXT);
                self.replace_input("");
                return;
            }
            _ => {}
        }
        if self.busy {
            self.status = "正在生成中，请等待完成或按 Esc 取消".to_owned();
            return;
        }
        if trimmed == "/clear" {
            let _ = self.cmd_tx.send(WorkerCmd::Reset);
            self.entries.clear();
            self.last_prompt_tokens = 0;
            self.scroll = 0;
            self.follow = true;
            self.push_notice("已开始新对话，之前的上下文已清空");
            self.replace_input("");
            return;
        }
        if let Some(force) = bicycle_llm::agent::parse_init_command(trimmed) {
            self.entries.push(Entry::User(trimmed.to_owned()));
            match self.cmd_tx.send(WorkerCmd::Init {
                command: trimmed.to_owned(),
                force,
            }) {
                Ok(()) => {
                    self.busy = true;
                    self.status = "正在扫描工作区并生成 AGENTS.md…".to_owned();
                    self.turn_started = Some(Instant::now());
                    self.follow = true;
                    self.replace_input("");
                }
                Err(_) => {
                    self.entries
                        .push(Entry::Error("后台 agent 不可用，无法执行 /init".to_owned()));
                }
            }
            return;
        }

        if self.history.last().map(String::as_str) != Some(trimmed) {
            self.history.push(trimmed.to_owned());
        }
        self.history_pos = None;
        self.draft.clear();
        self.entries.push(Entry::User(trimmed.to_owned()));
        match self.cmd_tx.send(WorkerCmd::Prompt(trimmed.to_owned())) {
            Ok(()) => {
                self.busy = true;
                self.status = "等待模型响应…".to_owned();
                self.turn_started = Some(Instant::now());
                self.follow = true;
                self.replace_input("");
            }
            Err(_) => {
                self.entries
                    .push(Entry::Error("后台 agent 不可用，无法发送消息".to_owned()));
            }
        }
    }

    fn apply(&mut self, msg: UiMsg) {
        match msg {
            UiMsg::Agent(AgentEvent::TurnStarted { round }) => {
                self.status = format!("第 {} 轮 · 模型思考中…", round + 1);
            }
            UiMsg::Agent(AgentEvent::TokenDelta { .. }) => {
                self.status = "正在生成回复…".to_owned();
            }
            UiMsg::Agent(AgentEvent::ToolStarted { name, arguments }) => {
                self.status = format!("正在调用工具 {name}…");
                self.entries.push(Entry::Tool {
                    name,
                    arguments: compact_args(&arguments),
                    output: None,
                    ok: false,
                });
            }
            UiMsg::Agent(AgentEvent::ToolFinished { name, ok, output }) => {
                let slot = self.entries.iter_mut().rev().find(|entry| {
                    matches!(
                        entry,
                        Entry::Tool {
                            name: n,
                            output: None,
                            ..
                        } if n == &name
                    )
                });
                match slot {
                    Some(entry) => {
                        if let Entry::Tool {
                            output: slot_out,
                            ok: slot_ok,
                            ..
                        } = entry
                        {
                            *slot_out = Some(output);
                            *slot_ok = ok;
                        }
                    }
                    None => self.entries.push(Entry::Tool {
                        name,
                        arguments: String::new(),
                        output: Some(output),
                        ok,
                    }),
                }
            }
            UiMsg::Agent(AgentEvent::Compacted {
                evicted,
                summary_tokens,
            }) => {
                self.push_notice(format!(
                    "上下文已压缩：归档 {evicted} 段早期对话，摘要约 {summary_tokens} tokens"
                ));
            }
            UiMsg::Agent(AgentEvent::Retrying {
                retry,
                max_retries,
                delay_ms,
                reason,
            }) => {
                self.push_notice(format!(
                    "模型调用失败（{reason}），{delay_ms}ms 后自动重试 {retry}/{max_retries}"
                ));
            }
            UiMsg::Agent(AgentEvent::Escalating {
                from_model,
                to_model,
                reason,
            }) => {
                self.push_notice(format!(
                    "小模型 {from_model} 结果未通过验证（{reason}），已升级到 {to_model} 继续处理…"
                ));
            }
            UiMsg::Agent(AgentEvent::Recalled { items, tokens }) => {
                self.status = format!("已自动召回 {items} 段相关历史（约 {tokens} tokens）…");
            }
            UiMsg::Agent(AgentEvent::Consolidated {
                evicted,
                summary_tokens,
            }) => {
                self.push_notice(format!(
                    "会话已整理：归档 {evicted} 段旧对话并更新摘要（约 {summary_tokens} tokens），细节可随时检索"
                ));
            }
            UiMsg::ContextUsage(prompt_tokens, prompt_budget) => {
                self.last_prompt_tokens = prompt_tokens;
                self.prompt_budget = prompt_budget;
            }
            UiMsg::Finished(Ok(outcome)) => {
                self.finish_turn();
                if !outcome.text.trim().is_empty() {
                    self.entries.push(Entry::Assistant(outcome.text));
                }
                if let Some(calls) = &outcome.tool_calls {
                    let names: Vec<String> = calls
                        .iter()
                        .map(|call| format!("{}({})", call.name, compact_args(&call.arguments)))
                        .collect();
                    self.push_notice(format!(
                        "已达到最大工具轮数，模型请求的以下调用未执行：{}",
                        names.join(", ")
                    ));
                }
                self.entries.push(Entry::Notice(format!(
                    "{} 轮 · prompt {} tokens / output {} tokens",
                    outcome.rounds, outcome.usage.prompt_tokens, outcome.usage.completion_tokens
                )));
            }
            UiMsg::Finished(Err(err)) => {
                self.finish_turn();
                self.entries.push(Entry::Error(err));
            }
            UiMsg::Cancelled => {
                self.finish_turn();
                self.push_notice("已取消本次生成");
            }
        }
    }

    fn finish_turn(&mut self) {
        self.busy = false;
        self.turn_started = None;
        self.status = "就绪".to_owned();
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next = match self.history_pos {
            Some(0) => return,
            Some(i) => i - 1,
            None => {
                self.draft = self.input_text();
                self.history.len() - 1
            }
        };
        self.history_pos = Some(next);
        let text = self.history[next].clone();
        self.replace_input(&text);
    }

    fn history_next(&mut self) {
        let Some(pos) = self.history_pos else {
            return;
        };
        if pos + 1 < self.history.len() {
            self.history_pos = Some(pos + 1);
            let text = self.history[pos + 1].clone();
            self.replace_input(&text);
        } else {
            self.history_pos = None;
            let draft = std::mem::take(&mut self.draft);
            self.replace_input(&draft);
        }
    }

    fn scroll_up(&mut self, amount: usize) {
        self.follow = false;
        self.scroll = self.scroll.saturating_sub(amount);
    }

    fn scroll_down(&mut self, amount: usize) {
        self.scroll = self.scroll.saturating_add(amount).min(self.max_scroll);
        if self.scroll >= self.max_scroll {
            self.follow = true;
        }
    }

    fn handle_terminal_event(&mut self, event: Event) {
        match event {
            Event::Key(key) => self.handle_key(key),
            Event::Paste(text) => {
                self.textarea.insert_str(text);
            }
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => self.scroll_up(SCROLL_STEP),
                MouseEventKind::ScrollDown => self.scroll_down(SCROLL_STEP),
                _ => {}
            },
            _ => {}
        }
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        match key.code {
            KeyCode::Char('c' | 'C') if ctrl => self.should_quit = true,
            KeyCode::Char('d' | 'D') if ctrl && self.input_text().trim().is_empty() => {
                self.should_quit = true;
            }
            KeyCode::Char('j') if ctrl => self.textarea.insert_newline(),
            KeyCode::Enter if ctrl || alt || shift => self.textarea.insert_newline(),
            KeyCode::Enter => self.submit(),
            KeyCode::Esc => {
                if self.busy {
                    if self.cancel_tx.send(()).is_ok() {
                        self.status = "正在取消…".to_owned();
                    }
                } else {
                    self.replace_input("");
                }
            }
            KeyCode::PageUp => self.scroll_up(self.page_height),
            KeyCode::PageDown => self.scroll_down(self.page_height),
            KeyCode::End => self.follow = true,
            KeyCode::Up if self.textarea.cursor().0 == 0 => self.history_prev(),
            KeyCode::Down if self.textarea.cursor().0 + 1 == self.textarea.lines().len() => {
                self.history_next();
            }
            _ => {
                self.textarea.input(key);
            }
        }
    }

    fn transcript_lines(&self) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        for entry in &self.entries {
            match entry {
                Entry::User(text) => {
                    for (i, row) in text.lines().enumerate() {
                        let prefix = if i == 0 { "你 › " } else { "     " };
                        lines.push(Line::from(vec![
                            Span::styled(
                                prefix,
                                Style::default()
                                    .fg(Color::Cyan)
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(row.to_owned(), Style::default().fg(Color::White)),
                        ]));
                    }
                }
                Entry::Assistant(text) => {
                    for (i, row) in text.lines().enumerate() {
                        let prefix = if i == 0 { "助手 › " } else { "      " };
                        lines.push(Line::from(vec![
                            Span::styled(
                                prefix,
                                Style::default()
                                    .fg(Color::Green)
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(row.to_owned(), Style::default().fg(Color::Gray)),
                        ]));
                    }
                }
                Entry::Tool {
                    name,
                    arguments,
                    output,
                    ok,
                } => {
                    lines.push(Line::from(vec![
                        Span::styled("  ⚙ ", Style::default().fg(Color::Magenta)),
                        Span::styled(
                            name.clone(),
                            Style::default()
                                .fg(Color::Magenta)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!("({arguments})"),
                            Style::default().fg(Color::DarkGray),
                        ),
                    ]));
                    if let Some(output) = output {
                        let style = if *ok {
                            Style::default().fg(Color::DarkGray)
                        } else {
                            Style::default().fg(Color::Red)
                        };
                        let mut rows = output.lines();
                        for _ in 0..MAX_TOOL_OUTPUT_LINES {
                            let Some(row) = rows.next() else { break };
                            lines.push(Line::styled(format!("    {row}"), style));
                        }
                        if rows.next().is_some() {
                            lines.push(Line::styled(
                                "    …（输出过长已省略）".to_owned(),
                                Style::default()
                                    .fg(Color::DarkGray)
                                    .add_modifier(Modifier::ITALIC),
                            ));
                        }
                    }
                }
                Entry::Notice(text) => {
                    for row in text.lines() {
                        lines.push(Line::styled(
                            format!("  {row}"),
                            Style::default().fg(Color::DarkGray),
                        ));
                    }
                }
                Entry::Error(text) => {
                    for row in text.lines() {
                        lines.push(Line::styled(
                            format!("  错误：{row}"),
                            Style::default().fg(Color::Red),
                        ));
                    }
                }
            }
            lines.push(Line::default());
        }
        lines
    }

    fn render(&mut self, frame: &mut Frame) {
        let input_rows = (self.textarea.lines().len() as u16).clamp(1, MAX_INPUT_LINES) + 2;
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(3),
                Constraint::Length(1),
                Constraint::Length(input_rows),
                Constraint::Length(1),
            ])
            .split(frame.area());

        self.render_header(frame, chunks[0]);
        self.render_transcript(frame, chunks[1]);
        self.render_status(frame, chunks[2]);
        frame.render_widget(&self.textarea, chunks[3]);
        self.render_footer(frame, chunks[4]);
    }

    fn render_header(&self, frame: &mut Frame, area: ratatui::layout::Rect) {
        let kind = match self.config.provider.kind {
            ProviderKind::OpenAi => "openai",
            ProviderKind::Anthropic => "anthropic",
        };
        let workspace = self.config.workspace.display().to_string();
        let line = Line::from(vec![
            Span::styled(
                " bicycle-llm ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    "  {}  ·  {}  ·  上下文 {}  ·  {}",
                    self.config.provider.model,
                    kind,
                    self.config.agent.budget.window_tokens,
                    workspace
                ),
                Style::default().fg(Color::DarkGray),
            ),
        ]);
        frame.render_widget(Paragraph::new(line), area);
    }

    fn render_transcript(&mut self, frame: &mut Frame, area: ratatui::layout::Rect) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray))
            .title(" 对话 ");
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let lines = self.transcript_lines();
        let probe = Paragraph::new(lines.clone()).wrap(Wrap { trim: false });
        let total = probe.line_count(inner.width);
        let viewport = usize::from(inner.height).max(1);
        self.page_height = viewport;
        self.max_scroll = total.saturating_sub(viewport);
        if self.follow {
            self.scroll = self.max_scroll;
        } else {
            self.scroll = self.scroll.min(self.max_scroll);
        }

        let offset = u16::try_from(self.scroll).unwrap_or(u16::MAX);
        frame.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .scroll((offset, 0)),
            inner,
        );
    }

    fn render_status(&self, frame: &mut Frame, area: ratatui::layout::Rect) {
        let line = if self.busy {
            let elapsed_ms = self
                .turn_started
                .map(|t| t.elapsed().as_millis())
                .unwrap_or_default();
            let frame_idx = (elapsed_ms / SPINNER_INTERVAL.as_millis()) as usize % SPINNER.len();
            Line::from(vec![
                Span::styled(
                    format!(" {} ", SPINNER[frame_idx]),
                    Style::default().fg(Color::Yellow),
                ),
                Span::styled(
                    format!(
                        "{} ({:.0}s) · Esc 取消",
                        self.status,
                        elapsed_ms as f64 / 1000.0
                    ),
                    Style::default().fg(Color::Yellow),
                ),
            ])
        } else {
            Line::from(vec![
                Span::styled(" ● ", Style::default().fg(Color::Green)),
                Span::styled(self.status.clone(), Style::default().fg(Color::DarkGray)),
            ])
        };
        frame.render_widget(Paragraph::new(line), area);
    }

    fn render_footer(&self, frame: &mut Frame, area: ratatui::layout::Rect) {
        let line = Line::styled(
            " Enter 发送 · Shift+Enter 换行 · /help 帮助 · /clear 新对话 · Ctrl+C 退出",
            Style::default().fg(Color::DarkGray),
        );
        frame.render_widget(Paragraph::new(line), area);
    }
}

fn compact_args(value: &serde_json::Value) -> String {
    let raw = value.to_string();
    if raw.chars().count() <= MAX_ARG_CHARS {
        raw
    } else {
        let prefix: String = raw.chars().take(MAX_ARG_CHARS).collect();
        format!("{prefix}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bicycle_llm::Usage;
    use ratatui::{Terminal, backend::TestBackend};

    fn test_app() -> (
        App,
        mpsc::UnboundedReceiver<WorkerCmd>,
        mpsc::UnboundedReceiver<()>,
    ) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (cancel_tx, cancel_rx) = mpsc::unbounded_channel();
        let config = RuntimeConfig::from_env();
        (App::new(config, cmd_tx, cancel_tx), cmd_rx, cancel_rx)
    }

    #[test]
    fn init_slash_command_queues_init_cmd_and_blocks_while_busy() {
        let (mut app, mut cmd_rx, _cancel_rx) = test_app();
        app.submit_text("/init".to_owned());
        assert!(app.busy);
        assert_eq!(app.input_text(), "");
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(WorkerCmd::Init { ref command, force: false }) if command == "/init"
        ));

        app.submit_text("/init force".to_owned());
        assert!(
            cmd_rx.try_recv().is_err(),
            "busy app must not enqueue second /init"
        );
        app.busy = false;
        app.submit_text("/init force".to_owned());
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(WorkerCmd::Init { ref command, force: true }) if command == "/init force"
        ));
    }

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn submit_queues_prompt_and_tracks_busy() {
        let (mut app, mut cmd_rx, mut cancel_rx) = test_app();
        app.replace_input("你好\n第二行");
        app.handle_terminal_event(key(KeyCode::Enter));
        assert!(app.busy);
        assert_eq!(app.input_text(), "");
        assert!(matches!(cmd_rx.try_recv(), Ok(WorkerCmd::Prompt(s)) if s == "你好\n第二行"));

        // While busy, Enter keeps the draft instead of submitting.
        app.replace_input("先别发");
        app.handle_terminal_event(key(KeyCode::Enter));
        assert_eq!(app.input_text(), "先别发");
        assert!(cmd_rx.try_recv().is_err());

        // Esc cancels the running turn through the cancel channel.
        app.handle_terminal_event(key(KeyCode::Esc));
        assert_eq!(app.status, "正在取消…");
        assert!(cancel_rx.try_recv().is_ok());
    }

    #[test]
    fn slash_commands_and_exit_aliases() {
        let (mut app, mut cmd_rx, _) = test_app();
        app.submit_text("/help".to_owned());
        assert!(matches!(app.entries.last(), Some(Entry::Notice(_))));

        app.submit_text("真实问题".to_owned());
        assert_eq!(app.entries.len(), 2);

        // /clear is deferred-rejected while a turn is running.
        app.submit_text("/clear".to_owned());
        assert_eq!(app.entries.len(), 2);
        assert!(cmd_rx.try_recv().is_ok());
        assert!(cmd_rx.try_recv().is_err());

        // Once idle again, /clear resets context and transcript.
        app.apply(UiMsg::Cancelled);
        app.submit_text("/clear".to_owned());
        assert!(app.entries.len() == 1 && app.scroll == 0);
        assert!(matches!(cmd_rx.try_recv(), Ok(WorkerCmd::Reset)));

        app.submit_text(":q".to_owned());
        assert!(app.should_quit);
    }

    #[test]
    fn agent_events_render_tool_and_outcome() {
        let (mut app, _, _) = test_app();
        app.apply(UiMsg::Agent(AgentEvent::ToolStarted {
            name: "read_file".into(),
            arguments: serde_json::json!({"path": "Cargo.toml"}),
        }));
        app.apply(UiMsg::Agent(AgentEvent::ToolFinished {
            name: "read_file".into(),
            ok: true,
            output: "line1\nline2".into(),
        }));
        assert!(matches!(
            app.entries.last(),
            Some(Entry::Tool {
                ok: true,
                output: Some(_),
                ..
            })
        ));

        app.apply(UiMsg::Finished(Ok(AgentOutcome {
            text: "完成".into(),
            tool_calls: None,
            usage: Usage::new(10, 5),
            finish: FinishReason::Stop,
            rounds: 1,
        })));
        assert!(!app.busy);
        assert!(
            matches!(app.entries.iter().rev().nth(1), Some(Entry::Assistant(t)) if t == "完成")
        );
    }

    #[test]
    fn history_navigation_and_draft_restore() {
        let (mut app, _, _) = test_app();
        app.submit_text("第一条".into());
        app.apply(UiMsg::Finished(Err("offline".into())));
        app.submit_text("第二条".into());
        app.apply(UiMsg::Finished(Err("offline".into())));

        app.replace_input("草稿");
        app.handle_terminal_event(key(KeyCode::Up));
        assert_eq!(app.input_text(), "第二条");
        app.handle_terminal_event(key(KeyCode::Up));
        assert_eq!(app.input_text(), "第一条");
        app.handle_terminal_event(key(KeyCode::Down));
        assert_eq!(app.input_text(), "第二条");
        app.handle_terminal_event(key(KeyCode::Down));
        assert_eq!(app.input_text(), "草稿");
    }

    #[test]
    fn render_follows_tail_and_scrolls_back() {
        let (mut app, _, _) = test_app();
        for i in 0..30 {
            app.entries
                .push(Entry::Assistant(format!("line {i} {}", "wrap ".repeat(4))));
        }
        let mut terminal = Terminal::new(TestBackend::new(60, 16)).expect("backend");
        terminal.draw(|f| app.render(f)).expect("draw");
        assert!(app.follow && app.max_scroll > 0 && app.scroll == app.max_scroll);

        app.handle_terminal_event(key(KeyCode::PageUp));
        assert!(!app.follow && app.scroll < app.max_scroll);
        app.handle_terminal_event(key(KeyCode::End));
        terminal.draw(|f| app.render(f)).expect("draw");
        assert!(app.follow && app.scroll == app.max_scroll);
    }
}
