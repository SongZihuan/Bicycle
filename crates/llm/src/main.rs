//! Standalone `bicycle-llm` entry point.
//!
//! The same core is embedded by the router. This binary only adds argument
//! parsing, an interactive loop and a chunked file-reading command.

use std::io::{self, BufRead, Write};

use anyhow::{Context, bail};
use bicycle_llm::{
    Agent, AgentRuntime, ContextBudget, HttpProvider, ProviderKind, RuntimeConfig, Workspace,
};

#[derive(Debug, Clone, Default)]
struct Cli {
    provider: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    model: Option<String>,
    workspace: Option<String>,
    context: Option<usize>,
    max_output: Option<u32>,
    max_rounds: Option<usize>,
    mcp_config: Option<String>,
    read: Option<String>,
    prompt: Vec<String>,
    help: bool,
    version: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = parse_args(std::env::args().skip(1))?;
    if cli.help {
        print_help();
        return Ok(());
    }
    if cli.version {
        println!("bicycle-llm {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(io::stderr)
        .init();

    let config = build_config(cli.clone())?;
    if let Some(path) = &cli.read {
        let question = cli.prompt.join(" ");
        let runtime = AgentRuntime::new(config);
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
    if prompt.trim().is_empty() {
        repl(config).await
    } else {
        let runtime = AgentRuntime::new(config);
        let outcome = runtime.run_once(&prompt).await.context("agent failed")?;
        println!("{}", outcome.text);
        Ok(())
    }
}

fn build_config(cli: Cli) -> anyhow::Result<RuntimeConfig> {
    let mut config = RuntimeConfig::from_env();
    if let Some(provider) = cli.provider {
        config.provider.kind = ProviderKind::parse(&provider).ok_or_else(|| {
            anyhow::anyhow!("未知 provider：{provider}（可选 openai / anthropic）")
        })?;
    }
    if let Some(base_url) = cli.base_url {
        config.provider.base_url = base_url;
    }
    if let Some(api_key) = cli.api_key {
        config.provider.api_key = api_key;
    }
    if let Some(model) = cli.model {
        config.provider.model = model;
    }
    if let Some(workspace) = cli.workspace {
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
    if let Some(path) = cli.mcp_config {
        config.mcp = bicycle_llm::runtime::load_mcp(&path);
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

fn parse_args(mut args: impl Iterator<Item = String>) -> anyhow::Result<Cli> {
    let mut cli = Cli::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => cli.help = true,
            "-V" | "--version" => cli.version = true,
            "--provider" => cli.provider = Some(next_value(&mut args, "--provider")?),
            "--base-url" => cli.base_url = Some(next_value(&mut args, "--base-url")?),
            "--api-key" => cli.api_key = Some(next_value(&mut args, "--api-key")?),
            "--model" => cli.model = Some(next_value(&mut args, "--model")?),
            "--workspace" => cli.workspace = Some(next_value(&mut args, "--workspace")?),
            "--read" => cli.read = Some(next_value(&mut args, "--read")?),
            "--context" => cli.context = Some(parse_number(&next_value(&mut args, "--context")?)?),
            "--max-output" => {
                cli.max_output = Some(parse_number(&next_value(&mut args, "--max-output")?)?)
            }
            "--max-rounds" => {
                cli.max_rounds = Some(parse_number(&next_value(&mut args, "--max-rounds")?)?)
            }
            "--mcp-config" => cli.mcp_config = Some(next_value(&mut args, "--mcp-config")?),
            other if other.starts_with('-') => bail!("未知参数：{other}"),
            other => cli.prompt.push(other.to_owned()),
        }
    }
    Ok(cli)
}

fn next_value(args: &mut impl Iterator<Item = String>, flag: &str) -> anyhow::Result<String> {
    args.next()
        .ok_or_else(|| anyhow::anyhow!("{flag} 需要一个值"))
}

fn parse_number<T: std::str::FromStr>(value: &str) -> anyhow::Result<T> {
    value
        .parse()
        .map_err(|_| anyhow::anyhow!("不是有效数字：{value:?}"))
}

fn print_help() {
    println!(
        "bicycle-llm {}\n\
         独立运行的 Bicycle agent：通过 OpenAI / Anthropic 兼容 API 访问模型。\n\n\
         用法：\n\
         bicycle-llm [选项] [提示词]\n\
         bicycle-llm --read <文件> [问题]\n\n\
         选项：\n\
         --provider <openai|anthropic>   API 类型（默认 openai）\n\
         --base-url <URL>               端点根地址，可带或不带 /v1\n\
         --api-key <KEY>                API key\n\
         --model <ID>                   模型 id\n\
         --workspace <DIR>              agent 可读写的沙箱目录\n\
         --context <TOKENS>             模型上下文窗口\n\
         --max-output <TOKENS>          单次回答上限\n\
         --max-rounds <N>               工具轮数上限\n\
         --mcp-config <TOML>            MCP server 配置（stdio）\n\
         --read <文件>                  分段阅读文件并回答问题\n\
         -h, --help                     显示帮助\n\
         -V, --version                  显示版本\n\n\
         也可用 BICYCLE_LLM_PROVIDER / BASE_URL / API_KEY / MODEL / WORKSPACE /\n\
         CONTEXT / MAX_OUTPUT / MAX_ROUNDS / MCP_CONFIG 环境变量配置。\n\
         不带提示词时进入交互模式（exit 退出）。",
        env!("CARGO_PKG_VERSION")
    );
}
