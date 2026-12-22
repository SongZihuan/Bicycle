//! Unit tests extracted from `src/` module `config`.
//! Source module: `config`

use bicycle_protocol::state::BusyPolicy;
use bicycle_router::config::*;

#[test]
fn defaults_roundtrip_through_toml() {
    let config = RouterConfig::default();
    let text = toml::to_string_pretty(&config).unwrap();
    assert_eq!(toml::from_str::<RouterConfig>(&text).unwrap(), config);
}

#[test]
fn agent_tool_permissions() {
    let mut policy = AgentConfig::default();
    assert!(policy.permits("read_file"), "empty allowlist allows all");

    policy.allowed_tools = vec!["read_file".into()];
    assert!(policy.permits("read_file"));
    assert!(!policy.permits("write_file"));

    policy.denied_tools = vec!["read_file".into()];
    assert!(!policy.permits("read_file"), "deny wins over allow");

    policy.allowed_tools = vec!["*".into()];
    policy.denied_tools = vec!["*".into()];
    assert!(!policy.permits("anything"));
}

#[test]
fn mcp_servers_are_parsed() {
    let config: RouterConfig = toml::from_str(
        r#"
            [mcp.servers.filesystem]
            command = "npx"
            args = ["-y", "server-filesystem", "/data"]
            env = { NODE_NO_WARNINGS = "1" }
            "#,
    )
    .unwrap();
    let server = &config.mcp.servers["filesystem"];
    assert_eq!(server.command, "npx");
    assert_eq!(server.args.len(), 3);
    assert_eq!(server.env["NODE_NO_WARNINGS"], "1");
}

#[test]
fn missing_fields_fall_back_to_defaults() {
    let config: RouterConfig = toml::from_str("port = 9000\n").unwrap();
    assert_eq!(config.port, 9000);
    assert_eq!(config.bind, "0.0.0.0");
    assert_eq!(config.worker.default_ctx, 8192);
    assert_eq!(config.worker.switch_busy_policy, BusyPolicy::Drain);
    assert_eq!(config.log.level, "info");
    assert_eq!(config.log.file_prefix, "router");
    assert_eq!(config.api.max_body_mb, 16);
    assert_eq!(config.api.default_max_tokens, 4096);
    assert_eq!(config.api.sampling.top_k, 40);
    assert_eq!(config.advertise_host, None);
}

#[test]
fn api_section_overrides_defaults() {
    let config: RouterConfig = toml::from_str(
        r#"
            [api]
            key = "sk-test"
            max_body_mb = 4
            default_max_tokens = 128

            [api.sampling]
            temperature = 0.2
            top_k = 7
            "#,
    )
    .unwrap();
    assert_eq!(config.api.key.as_deref(), Some("sk-test"));
    assert_eq!(config.api.max_body_mb, 4);
    assert_eq!(config.api.default_max_tokens, 128);
    assert_eq!(config.api.sampling.temperature, 0.2);
    assert_eq!(config.api.sampling.top_k, 7);
    assert_eq!(
        config.api.sampling.top_p, 0.95,
        "unset fields keep their default"
    );
    assert_eq!(config.api.ttft_timeout_secs, 60);
}

#[test]
fn log_config_can_disable_file_output() {
    let config: RouterConfig = toml::from_str("[log]\nlevel = \"debug\"\nfile = false\n").unwrap();
    assert_eq!(config.log.level, "debug");
    assert!(!config.log.file);
}
