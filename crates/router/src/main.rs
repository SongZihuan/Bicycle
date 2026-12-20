use std::path::PathBuf;

use anyhow::Context;
use bicycle_router::{
    config::{RouterConfig, default_config_path},
    logging, server,
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config_path = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(default_config_path);
    let config = RouterConfig::load_or_default(&config_path).context("load router config")?;
    // Keep the guard alive for the whole run so buffered log lines are flushed.
    let _log_guard = logging::init(&config.log).context("init tracing")?;

    server::run(config).await
}
