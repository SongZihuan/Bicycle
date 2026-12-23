//! Standalone `bicycle-llm` entry point.
//!
//! The same core is embedded by the router. This binary adds `clap`-parsed
//! arguments, an interactive ratatui TUI, a plain line REPL for non-TTY stdin,
//! one-shot prompts and a chunked file-reading command.

mod tui;

use std::{
    io::{self, BufRead, IsTerminal, Write},
    sync::Mutex,
};

use anyhow::Context;
use bicycle_llm::{
    Agent, AgentRuntime, ContextBudget, HttpProvider, ProviderKind, RuntimeConfig, Workspace,
};
use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "bicycle-llm",
    version,
    about = "独立运行的 Bicycle agent：通过 OpenAI / Anthropic 兼容 API 访问模型",
    after_help = "环境变量：BICYCLE_LLM_PROVIDER / BICYCLE_LLM_BASE_URL / BICYCLE_LLM_API_KEY /\n\
                  BICYCLE_LLM_MODEL / BICYCLE_LLM_WORKSPACE / BICYCLE_LLM_CONTEXT /\n\
                  BICYCLE_LLM_MAX_OUTPUT / BICYCLE_LLM_MAX_ROUNDS / BICYCLE_LLM_MCP_CONFIG\n\n\
                  不带提示词且 stdin/stdout 为终端时默认进入 TUI 界面。"
)]
struct Cli {
    /// API 类型（openai / anthropic，默认 openai）
    #[arg(long, value_name = "KIND")]
    provider: Option<String>,

    /// 端点根地址，可带或不带 /v1
    #[arg(long, value_name = "URL")]
    base_url: Option<String>,

    /// API key
    #[arg(long, value_name = "KEY")]
    api_key: Option<String>,

    /// 模型 id
    #[arg(long, value_name = "ID")]
    model: Option<String>,

    /// agent 可读写的沙箱目录
    #[arg(long, value_name = "DIR")]
    workspace: Option<String>,

    /// 模型上下文窗口（tokens）
    #[arg(long, value_name = "TOKENS")]
    context: Option<usize>,

    /// 单次回答 token 上限
    #[arg(long, value_name = "TOKENS")]
    max_output: Option<u32>,

    /// 工具轮数上限
    #[arg(long, value_name = "N")]
    max_rounds: Option<usize>,

    /// MCP server 配置（TOML，stdio）
    #[arg(long, value_name = "TOML")]
    mcp_config: Option<String>,

    /// 分段阅读文件并回答问题
    #[arg(long, value_name = "FILE")]
    read: Option<String>,

    /// 强制使用 TUI 交互界面（可在后面带初始提示词）
    #[arg(long, conflicts_with = "no_tui")]
    tui: bool,

    /// 强制使用普通行模式 REPL（不进入 TUI）
    #[arg(long)]
    no_tui: bool,

    /// 非交互模式下的提示词；为空时进入交互模式
    #[arg(value_name = "提示词")]
    prompt: Vec<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    if let Some(path) = &cli.read {
        init_tracing(false);
        let question = cli.prompt.join(" ");
        let runtime = AgentRuntime::new(build_config(&cli)?);
        let outcome = runtime
            .deep_read(path, &question)
            .await
            .context("deep read failed")?;
        println!("{}", outcome.answer);
        if outcome.truncated {
            eprintln!("提示：文件超过读取上限，只处理了前一部分。");
        }
        return Ok(());
    }

    let prompt = cli.prompt.join(" ");
    let use_tui = cli.tui
        || (!cli.no_tui
            && prompt.trim().is_empty()
            && io::stdin().is_terminal()
            && io::stdout().is_terminal());
    init_tracing(use_tui);

    let config = build_config(&cli)?;
    if use_tui {
        let initial = (!prompt.trim().is_empty()).then_some(prompt);
        return tui::run(config, initial).await;
    }

    if prompt.trim().is_empty() {
        repl(config).await
    } else {
        let runtime = AgentRuntime::new(config);
        let outcome = runtime.run_once(&prompt).await.context("agent failed")?;
        println!("{}", outcome.text);
        Ok(())
    }
}

/// Initialize tracing without ever writing to stderr over the TUI screen.
fn init_tracing(to_file: bool) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    if to_file {
        let path = std::env::temp_dir().join("bicycle-llm.log");
        if let Ok(file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(Mutex::new(file))
                .init();
        }
        return;
    }
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .init();
}

fn build_config(cli: &Cli) -> anyhow::Result<RuntimeConfig> {
    let mut config = RuntimeConfig::from_env();
    if let Some(provider) = &cli.provider {
        config.provider.kind = ProviderKind::parse(provider).ok_or_else(|| {
            anyhow::anyhow!("未知 provider：{provider}（可选 openai / anthropic）")
        })?;
    }
    if let Some(base_url) = &cli.base_url {
        config.provider.base_url = base_url.clone();
    }
    if let Some(api_key) = &cli.api_key {
        config.provider.api_key = api_key.clone();
    }
    if let Some(model) = &cli.model {
        config.provider.model = model.clone();
    }
    if let Some(workspace) = &cli.workspace {
        config.workspace = workspace.into();
    }
    let window = cli.context;
    let max_output = cli.max_output;
    if let Some(max_output) = max_output {
        config.agent.max_output_tokens = max_output;
    }
    if window.is_some() || max_output.is_some() {
        config.agent.budget = ContextBudget::new(
            window.unwrap_or(config.agent.budget.window_tokens),
            max_output.unwrap_or(config.agent.max_output_tokens) as usize,
        );
    }
    if let Some(rounds) = cli.max_rounds {
        config.agent.max_rounds = rounds.max(1);
    }
    if let Some(path) = &cli.mcp_config {
        config.mcp = bicycle_llm::runtime::load_mcp(path);
    }
    Ok(config)
}

async fn repl(config: RuntimeConfig) -> anyhow::Result<()> {
    let provider = HttpProvider::new(config.provider.clone())?;
    let workspace = Workspace::open(config.workspace.clone())?;
    let mut agent = Agent::new(provider, workspace, config.agent);
    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();
    loop {
        print!("› ");
        io::stdout().flush()?;
        let Some(line) = lines.next() else {
            break;
        };
        let line = line?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if matches!(line, "exit" | "quit" | ":q") {
            break;
        }
        match agent.run(line).await {
            Ok(outcome) => println!("{}", outcome.text),
            Err(err) => eprintln!("错误：{err}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_flags_and_prompt() {
        let cli = Cli::try_parse_from([
            "bicycle-llm",
            "--provider",
            "anthropic",
            "--model",
            "claude-test",
            "--context",
            "8192",
            "--max-rounds",
            "3",
            "你好",
            "世界",
        ])
        .expect("valid args");
        assert_eq!(cli.provider.as_deref(), Some("anthropic"));
        assert_eq!(cli.context, Some(8192));
        assert_eq!(cli.prompt.join(" "), "你好 世界");
    }

    #[test]
    fn tui_flags_conflict_and_unknown_flag_rejected() {
        assert!(Cli::try_parse_from(["bicycle-llm", "--tui", "--no-tui"]).is_err());
        assert!(Cli::try_parse_from(["bicycle-llm", "--bogus"]).is_err());
    }

    #[test]
    fn unknown_provider_is_reported() {
        let cli = Cli::try_parse_from(["bicycle-llm", "--provider", "nope"]).expect("args parse");
        let Err(err) = build_config(&cli) else {
            panic!("expected provider error, got Ok");
        };
        assert!(err.to_string().contains("未知 provider"), "{err}");
    }
}
