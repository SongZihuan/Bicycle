//! Router configuration, stored at `~/.bicycle/config.toml`.

use std::path::{Path, PathBuf};

use bicycle_protocol::state::BusyPolicy;
use serde::{Deserialize, Serialize};

pub const CONFIG_FILE_NAME: &str = "config.toml";

/// Base data directory: `$BICYCLE_HOME`, else `$USERPROFILE/.bicycle`
/// (Windows) or `$HOME/.bicycle`.
pub fn default_data_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("BICYCLE_HOME") {
        return PathBuf::from(home);
    }
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".bicycle")
}

pub fn default_config_path() -> PathBuf {
    default_data_dir().join(CONFIG_FILE_NAME)
}

/// Top-level router configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RouterConfig {
    /// Address to listen on; `0.0.0.0` accepts phones on the LAN.
    pub bind: String,
    pub port: u16,
    /// Port of the worker gRPC endpoint (phones dial this).
    pub worker_port: u16,
    /// Require TLS on the worker link (recommended; disable only for debugging).
    pub tls: bool,
    /// Serve the HTTP API (`/v1`, `/control`, files) over TLS with the same
    /// self-signed identity. Off by default for compatibility; production
    /// deployments should turn it on (or terminate TLS in a reverse proxy).
    pub http_tls: bool,
    pub data_dir: PathBuf,
    /// Name shown on the phone when pairing.
    pub router_name: String,
    /// Address embedded in the pairing QR code. `None` auto-detects the LAN
    /// address (or uses `bind` when it is a concrete IP).
    pub advertise_host: Option<String>,
    pub repo: RepoConfig,
    pub worker: WorkerDefaults,
    /// How phones are allowed to pair.
    pub pairing: PairingConfig,
    /// Run this PC itself as a worker (local llama.cpp inference).
    pub local_worker: LocalWorkerConfig,
    /// Knowledge-base embedding model and local embedding node settings.
    pub kb: KbConfig,
    /// Enable mDNS discovery (requires network support).
    pub mdns: bool,
    /// Enable the UDP broadcast fallback for networks that filter mDNS.
    pub udp_discovery: bool,
    /// Bearer token protecting the file server and worker API.
    /// `None` disables auth (development only).
    pub auth_token: Option<String>,
    /// OpenAI-compatible HTTP API (`/v1/*`) behavior.
    pub api: ApiConfig,
    /// Router-side agent loop and tool permissions.
    pub agent: AgentConfig,
    /// Small-model task routing (`"model": "auto"`).
    pub routing: RoutingConfig,
    /// External OpenAI / Anthropic compatible upstream providers. Models they
    /// serve are relayed over HTTP when local workers do not handle them (or
    /// immediately when the upstream sets `prefer = true`).
    pub upstreams: Vec<UpstreamProvider>,
    pub log: LogConfig,
}

/// Logging configuration for `tracing`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LogConfig {
    /// `EnvFilter` directive used when `RUST_LOG` is not set,
    /// e.g. `info`, `debug` or `bicycle_router=debug,info`.
    pub level: String,
    /// Also write logs to daily-rolling files in `dir`.
    pub file: bool,
    /// Directory for rolling log files.
    pub dir: PathBuf,
    /// File name prefix; files roll daily as `<prefix>.<YYYY-MM-DD>`.
    pub file_prefix: String,
    /// Rolling files kept on disk; older ones are deleted at startup
    /// (0 = keep everything).
    pub max_files: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoConfig {
    /// Root of the model repository.
    pub path: PathBuf,
    /// Soft quota for downloaded models.
    pub max_size_gb: u64,
    /// Extra local directories searched before network sources: a file at
    /// `<dir>/<model_id>/<file>` is copied instead of downloaded.
    #[serde(default)]
    pub local_dirs: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkerDefaults {
    pub default_ctx: u32,
    pub switch_busy_policy: BusyPolicy,
}

/// What to do with a first-time pairing request from a discovered router.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairingApproval {
    /// Wait for the desktop console to decide.
    #[default]
    Ask,
    /// Agree automatically: trusted, console-less deployments.
    Allow,
    /// Refuse discovery pairing entirely (QR pairing still works).
    Deny,
}

/// Pairing policy for phones joining the router.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PairingConfig {
    /// What to do when a phone pairs through LAN discovery.
    pub approval: PairingApproval,
    /// How long a phone waits for a console decision (`ask` only).
    pub approval_timeout_secs: u64,
}

impl Default for PairingConfig {
    fn default() -> Self {
        Self {
            approval: PairingApproval::Ask,
            approval_timeout_secs: 120,
        }
    }
}

/// Knowledge-base embedding settings.
///
/// Short-term development standardizes on one strong multilingual model
/// (`bge-m3-q4_k_m`). Once a collection is created its model is persisted in
/// `kb_collections.embedding_model` and never switched behind the user's back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct KbConfig {
    /// Default embedding model id when a collection omits `embedding_model` or
    /// passes `"auto"`. Also warmed up on the local embedding node at startup.
    pub embedding_model: String,
    /// Automatically download the default embedding model in the background
    /// when it is missing from the local repository.
    pub auto_download_embedding_model: bool,
    /// Run a dedicated local (PC loopback) worker for embeddings so KB
    /// ingestion and retrieval work without a phone and without competing for
    /// chat model memory on phone workers.
    pub local_embedding: bool,
}

impl Default for KbConfig {
    fn default() -> Self {
        Self {
            embedding_model: bicycle_protocol::manifest::DEFAULT_EMBEDDING_MODEL_ID.into(),
            auto_download_embedding_model: true,
            local_embedding: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalWorkerConfig {
    /// Register the PC as a worker so models can run without a phone.
    pub enabled: bool,
    /// Device id in the registry and UI.
    pub device_id: String,
    /// Display name; empty uses `<router_name> (PC)`.
    pub name: String,
    /// Layers offloaded to the GPU backend. `<0` (default) = auto (all layers
    /// when a GPU backend such as Metal is available), `0` = CPU only, `>0` =
    /// exact layer count.
    pub n_gpu_layers: i32,
    /// Safety bound for the worker's model store, GiB.
    pub quota_gb: u64,
}

impl Default for LocalWorkerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            device_id: "pc-local".into(),
            name: String::new(),
            n_gpu_layers: -1,
            quota_gb: 200,
        }
    }
}

/// Settings for the OpenAI-compatible API served on `/v1/*`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApiConfig {
    /// Bearer key clients must send. `None` leaves the API open; when
    /// `auth_token` is set it is accepted here too.
    pub key: Option<String>,
    /// Browser origins allowed by CORS. Empty = any origin (development).
    pub allowed_origins: Vec<String>,
    /// Maximum request body size, MiB.
    pub max_body_mb: usize,
    /// `max_tokens` used when the request omits it (0 = engine default).
    pub default_max_tokens: u32,
    /// Max wait for the first worker frame, seconds.
    pub ttft_timeout_secs: u64,
    /// Max gap between two worker frames, seconds.
    pub token_timeout_secs: u64,
    /// Sampling defaults for fields the request leaves out.
    pub sampling: SamplingDefaults,
}

/// Default sampling parameters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SamplingDefaults {
    pub temperature: f32,
    pub top_p: f32,
    pub top_k: u32,
    pub repeat_penalty: f32,
}

impl Default for RouterConfig {
    fn default() -> Self {
        let data_dir = default_data_dir();
        Self {
            bind: "0.0.0.0".into(),
            port: 8443,
            worker_port: 8444,
            tls: true,
            http_tls: false,
            router_name: "Bicycle Router".into(),
            advertise_host: None,
            repo: RepoConfig {
                path: data_dir.join("repo"),
                max_size_gb: 200,
                local_dirs: Vec::new(),
            },
            worker: WorkerDefaults::default(),
            pairing: PairingConfig::default(),
            local_worker: LocalWorkerConfig::default(),
            kb: KbConfig::default(),
            mdns: true,
            udp_discovery: true,
            auth_token: None,
            api: ApiConfig::default(),
            agent: AgentConfig::default(),
            routing: RoutingConfig::default(),
            upstreams: Vec::new(),
            log: LogConfig::default(),
            data_dir,
        }
    }
}

/// Router workspace configuration for the console and embedded agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    /// Extra directories a session may use as its workspace, besides
    /// `<data_dir>/workspace`. Absolute paths; the desktop console lists them
    /// in its workspace selector.
    pub workspace_roots: Vec<PathBuf>,
    /// Max automatic retries per model call on transient failures (network,
    /// timeout, 429/5xx). Default 3 (up to 4 attempts total).
    pub max_retries: usize,
    /// First retry backoff in milliseconds (doubles per retry).
    pub retry_base_delay_ms: u64,
    /// Backoff ceiling in milliseconds.
    pub retry_max_delay_ms: u64,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            workspace_roots: Vec::new(),
            max_retries: 3,
            retry_base_delay_ms: 1000,
            retry_max_delay_ms: 8000,
        }
    }
}

/// Task routing: a small classifier model (or a heuristic fallback) labels a
/// request, and rules map the label to the model that runs it.
///
/// ```toml
/// [routing]
/// enabled = true
/// classifier_model = "qwen2.5-0.5b-instruct-q4_k_m"
/// default_model = "qwen2.5-7b-instruct-q4_k_m"
///
/// [[routing.rules]]
/// intent = "small_talk"
/// model = "qwen2.5-0.5b-instruct-q4_k_m"
///
/// [[routing.rules]]
/// intent = "tool_use"
/// model = "qwen2.5-7b-instruct-q4_k_m"
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RoutingConfig {
    /// Accept `"model": "auto"` requests.
    pub enabled: bool,
    /// Small model that classifies the request. Empty = heuristic only.
    pub classifier_model: String,
    /// Token budget for one classification; labels are a few tokens.
    pub classifier_max_tokens: u32,
    /// Deadline for the classifier, seconds.
    pub classifier_timeout_secs: u64,
    /// Model used when no rule matches the intent. Empty = the request fails.
    pub default_model: String,
    /// Intent → model rules; the first matching rule wins.
    pub rules: Vec<RoutingRule>,
    /// Small model that attempts requests first in SLM cascade mode.
    /// Together with `escalation_model` this implements
    /// `路由器 → SLM 执行 → 验证器 → 失败则升级 LLM`: `"auto"` sessions (and
    /// sessions explicitly using this SLM) run on `slm_model` first instead of
    /// being statically assigned straight to a large model. Empty = disabled.
    pub slm_model: String,
    /// Stronger LLM that takes over when the verifier rejects the SLM's result
    /// (broken envelope, repeated tool loop, persistent tool errors, empty or
    /// placeholder answer). Must also be non-empty for `slm_model` cascade.
    pub escalation_model: String,
}

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            classifier_model: String::new(),
            classifier_max_tokens: 8,
            classifier_timeout_secs: 5,
            default_model: String::new(),
            rules: Vec::new(),
            slm_model: String::new(),
            escalation_model: String::new(),
        }
    }
}

impl RoutingConfig {
    /// True when both `slm_model` and a distinct `escalation_model` are set.
    /// Cascade is enabled by these two explicit model settings alone (it does
    /// not require `enabled = true`, which governs intent-rule routing).
    pub fn cascade_enabled(&self) -> bool {
        !self.slm_model.trim().is_empty()
            && !self.escalation_model.trim().is_empty()
            && self.slm_model.trim() != self.escalation_model.trim()
    }
}

/// One routing rule: an intent label mapped to a model and optionally a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingRule {
    /// One of [`crate::inference::routing::INTENTS`].
    pub intent: String,
    /// Model that runs requests of this intent.
    pub model: String,
    /// Prefer this worker (device id) for the intent. It is only a hint: when
    /// the worker cannot serve the model or is unhealthy, placement falls
    /// back to the scheduler's normal order.
    #[serde(default)]
    pub device: Option<String>,
}

/// Upstream wire protocol spoken by an external model provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpstreamKind {
    /// OpenAI-compatible (`/v1/chat/completions`, `/v1/completions`, `/v1/embeddings`).
    #[default]
    OpenAi,
    /// Anthropic-compatible (`/v1/messages`, `/v1/messages/count_tokens`).
    Anthropic,
}

/// One external OpenAI- or Anthropic-compatible model endpoint.
///
/// ```toml
/// [[upstreams]]
/// name = "openai"
/// kind = "openai"
/// base_url = "https://api.openai.com/v1"
/// api_key_env = "OPENAI_API_KEY"
/// models = ["gpt-4o-mini"]
/// # prefer = true            # use upstream even for same-id local repo models
/// # model_map = { "my-alias" = "gpt-4o-mini" }
/// # ["*"] in `models` catches models no other route or worker claims.
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpstreamProvider {
    /// Label reported as `owned_by` in `/v1/models` and used in logs.
    pub name: String,
    /// Wire protocol of this endpoint (`openai` or `anthropic`).
    pub kind: UpstreamKind,
    /// Base URL, with or without a trailing `/v1`.
    pub base_url: String,
    /// Literal API key sent upstream (`Authorization: Bearer` for OpenAI,
    /// `x-api-key` for Anthropic).
    pub api_key: Option<String>,
    /// Environment variable read for the API key (used when `api_key` is unset).
    pub api_key_env: Option<String>,
    /// Public model ids routed here. `"*"` matches any model not matched exactly.
    pub models: Vec<String>,
    /// Optional public-name → upstream-model-id alias table.
    pub model_map: std::collections::BTreeMap<String, String>,
    /// Route listed models here even if the local repository has the same id.
    pub prefer: bool,
    /// Max seconds to wait for upstream response headers (time-to-first-byte).
    pub timeout_secs: u64,
}

impl Default for UpstreamProvider {
    fn default() -> Self {
        Self {
            name: String::new(),
            kind: UpstreamKind::default(),
            base_url: String::new(),
            api_key: None,
            api_key_env: None,
            models: Vec::new(),
            model_map: std::collections::BTreeMap::new(),
            prefer: false,
            timeout_secs: 300,
        }
    }
}

impl UpstreamProvider {
    /// Exact (non-wildcard) match: listed in `models` or a key of `model_map`.
    pub fn serves_exact(&self, model: &str) -> bool {
        self.models.iter().any(|entry| entry == model) || self.model_map.contains_key(model)
    }

    /// Whether this upstream can serve `model` (including `"*"` catch-all).
    pub fn serves(&self, model: &str) -> bool {
        self.serves_exact(model) || self.models.iter().any(|entry| entry == "*")
    }

    /// Model id to send to the upstream (`model_map` alias, else `model` itself).
    pub fn upstream_model(&self, model: &str) -> String {
        self.model_map
            .get(model)
            .cloned()
            .unwrap_or_else(|| model.to_owned())
    }

    /// Resolved API key: literal `api_key` first, then `api_key_env`.
    pub fn api_key(&self) -> Option<String> {
        if let Some(key) = self
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
        {
            return Some(key.to_owned());
        }
        let env_name = self.api_key_env.as_deref()?.trim();
        if env_name.is_empty() {
            return None;
        }
        std::env::var(env_name)
            .ok()
            .filter(|key| !key.trim().is_empty())
    }
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: "info".into(),
            file: true,
            dir: default_data_dir().join("logs"),
            file_prefix: "router".into(),
            max_files: 7,
        }
    }
}

impl Default for RepoConfig {
    fn default() -> Self {
        Self {
            path: default_data_dir().join("repo"),
            max_size_gb: 200,
            local_dirs: Vec::new(),
        }
    }
}

impl Default for WorkerDefaults {
    fn default() -> Self {
        Self {
            default_ctx: 8192,
            switch_busy_policy: BusyPolicy::Drain,
        }
    }
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            key: None,
            allowed_origins: [
                "tauri://localhost",
                "http://tauri.localhost",
                "http://localhost:1420",
                "http://127.0.0.1:1420",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            max_body_mb: 16,
            default_max_tokens: 4096,
            ttft_timeout_secs: 60,
            token_timeout_secs: 30,
            sampling: SamplingDefaults::default(),
        }
    }
}

impl Default for SamplingDefaults {
    fn default() -> Self {
        Self {
            temperature: 0.8,
            top_p: 0.95,
            top_k: 40,
            repeat_penalty: 1.1,
        }
    }
}

impl RouterConfig {
    /// Load the config file, writing defaults first if it does not exist.
    pub fn load_or_default(path: &Path) -> Result<Self, ConfigError> {
        if path.exists() {
            let text = std::fs::read_to_string(path)?;
            Ok(toml::from_str(&text)?)
        } else {
            let config = Self::default();
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, toml::to_string_pretty(&config)?)?;
            Ok(config)
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid config: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("cannot serialize config: {0}")]
    TomlSer(#[from] toml::ser::Error),
}

#[cfg(test)]
mod tests {
    use super::*;
    use bicycle_protocol::state::BusyPolicy;

    #[test]
    fn defaults_roundtrip_through_toml() {
        let config = RouterConfig::default();
        let text = toml::to_string_pretty(&config).unwrap();
        assert_eq!(toml::from_str::<RouterConfig>(&text).unwrap(), config);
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
        assert_eq!(
            config.kb.embedding_model,
            bicycle_protocol::manifest::DEFAULT_EMBEDDING_MODEL_ID
        );
        assert!(config.kb.auto_download_embedding_model);
        assert!(config.kb.local_embedding);
    }

    #[test]
    fn kb_section_overrides_only_specified_fields() {
        let config: RouterConfig = toml::from_str("[kb]\nlocal_embedding = false\n").unwrap();
        assert!(!config.kb.local_embedding);
        assert_eq!(
            config.kb.embedding_model,
            bicycle_protocol::manifest::DEFAULT_EMBEDDING_MODEL_ID
        );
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
        let config: RouterConfig =
            toml::from_str("[log]\nlevel = \"debug\"\nfile = false\n").unwrap();
        assert_eq!(config.log.level, "debug");
        assert!(!config.log.file);
    }
}
