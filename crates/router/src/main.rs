use std::path::PathBuf;

use anyhow::Context;
use bicycle_router::{
    config::{RouterConfig, default_config_path},
    logging, server,
};

/// `0.1.0 (fa47b58)`: crate version plus the commit this binary was built from.
const VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("BICYCLE_GIT_HASH"),
    ")"
);

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut config_path: Option<PathBuf> = None;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "-h" | "--help" => {
                print_help();
                return Ok(());
            }
            "-V" | "--version" => {
                println!("bicycle-router {VERSION}");
                return Ok(());
            }
            other if other.starts_with('-') => {
                eprintln!("未知参数：{other}");
                print_help();
                std::process::exit(2);
            }
            other => config_path = Some(PathBuf::from(other)),
        }
    }

    let config_path = config_path.unwrap_or_else(default_config_path);
    let config = RouterConfig::load_or_default(&config_path).context("load router config")?;
    // Keep the guard alive for the whole run so buffered log lines are flushed.
    let _log_guard = logging::init(&config.log).context("init tracing")?;

    server::run(config).await
}

fn print_help() {
    println!("bicycle-router {VERSION}");
    println!("PC 路由端：模型仓库、设备管理、调度与 OpenAI 兼容 API。");
    println!();
    println!("用法：bicycle-router [配置文件路径]");
    println!("  -h, --help      显示本帮助");
    println!("  -V, --version   显示版本");
    println!();
    println!("不带参数时读取 {}。", default_config_path().display());
}
