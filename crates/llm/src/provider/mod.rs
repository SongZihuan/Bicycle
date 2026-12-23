//! Provider-facing chat API.
//!
//! The agent core only knows [`ChatProvider`]: an OpenAI-compatible endpoint and
//! an Anthropic-compatible endpoint are two implementations of the same small
//! interface. Both speak plain text; tool calls are the agent's own JSON
//! envelope, so no provider-specific tool channel is required.

mod anthropic;
#[cfg(test)]
pub(crate) mod mock;
mod openai;

use std::{collections::VecDeque, future::Future, time::Duration};

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

/// Default Anthropic API version header.
pub const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
/// Default request timeout, matching the router's generation budget.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(180);

/// Role of one provider message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
}

impl Role {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }
}

/// One provider message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: content.into(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
        }
    }
}

/// Token counters reported by a provider (zero when it reports none).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
}

impl Usage {
    pub const fn new(prompt_tokens: u32, completion_tokens: u32) -> Self {
        Self {
            prompt_tokens,
            completion_tokens,
        }
    }

    pub const fn total(self) -> u32 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }

    pub fn add(&mut self, other: Self) {
        self.prompt_tokens = self.prompt_tokens.saturating_add(other.prompt_tokens);
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(other.completion_tokens);
    }
}

/// Why the provider stopped generating.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinishReason {
    Stop,
    Length,
    ToolCalls,
    Other(String),
}

impl FinishReason {
    pub fn from_wire(value: Option<&str>) -> Self {
        match value {
            None | Some("stop" | "end_turn" | "stop_sequence") => Self::Stop,
            Some("length" | "max_tokens") => Self::Length,
            Some("tool_calls" | "tool_use") => Self::ToolCalls,
            Some(other) => Self::Other(other.to_owned()),
        }
    }
}

/// One completion request. Tool definitions are deliberately absent: the agent
/// expresses tools as a JSON envelope in the prompt, which every provider can
/// follow and which small models handle better than native tool channels.
#[derive(Debug, Clone, PartialEq)]
pub struct CompletionRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub max_tokens: u32,
    pub temperature: f32,
    pub stop: Vec<String>,
    /// Optional GBNF grammar for constrained decoding on workers that support
    /// it (`GenerateRequest.grammar_gbnf`). `None` means unconstrained sampling.
    pub grammar_gbnf: Option<String>,
}

impl CompletionRequest {
    pub fn new(model: impl Into<String>, messages: Vec<Message>) -> Self {
        Self {
            model: model.into(),
            messages,
            max_tokens: 512,
            temperature: 0.2,
            stop: Vec::new(),
            grammar_gbnf: None,
        }
    }
}

/// One aggregated provider reply.
#[derive(Debug, Clone, PartialEq)]
pub struct Completion {
    pub text: String,
    pub usage: Usage,
    pub finish: FinishReason,
}

/// One event of a streaming reply.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// A text delta.
    Text(String),
    /// End of the reply with the accumulated counters.
    Finished { usage: Usage, finish: FinishReason },
}

/// Provider-agnostic reply stream.
///
/// `next` stays a plain async method so the crate does not depend on a stream
/// combinator library.
#[derive(Debug)]
pub struct CompletionStream {
    buffered: VecDeque<Result<StreamEvent, ProviderError>>,
    receiver: Option<mpsc::Receiver<Result<StreamEvent, ProviderError>>>,
}

impl CompletionStream {
    /// A one-shot stream over an already aggregated reply.
    pub fn from_completion(completion: Completion) -> Self {
        let mut buffered = VecDeque::new();
        if !completion.text.is_empty() {
            buffered.push_back(Ok(StreamEvent::Text(completion.text)));
        }
        buffered.push_back(Ok(StreamEvent::Finished {
            usage: completion.usage,
            finish: completion.finish,
        }));
        Self {
            buffered,
            receiver: None,
        }
    }

    /// Wrap a channel of stream events into a `CompletionStream` (for custom
    /// providers bridging external runtimes such as local worker loops).
    pub fn from_receiver(receiver: mpsc::Receiver<Result<StreamEvent, ProviderError>>) -> Self {
        Self {
            buffered: VecDeque::new(),
            receiver: Some(receiver),
        }
    }

    /// Next event, or `None` when the provider stream is exhausted.
    pub async fn next(&mut self) -> Option<Result<StreamEvent, ProviderError>> {
        if let Some(event) = self.buffered.pop_front() {
            return Some(event);
        }
        match &mut self.receiver {
            Some(receiver) => receiver.recv().await,
            None => None,
        }
    }
}

/// A chat backend.
///
/// Implementations return one complete reply; streaming stays an adapter
/// concern so the agent loop is identical for every provider.
pub trait ChatProvider: Send + Sync {
    /// Model name sent with every request.
    fn model(&self) -> &str;

    /// Run one completion.
    fn complete(
        &self,
        request: CompletionRequest,
    ) -> impl Future<Output = Result<Completion, ProviderError>> + Send;

    /// Stream one completion. The default adapts [`complete`](Self::complete)
    /// into a one-shot stream, so simple providers only implement the
    /// aggregated call.
    fn complete_stream(
        &self,
        request: CompletionRequest,
    ) -> impl Future<Output = Result<CompletionStream, ProviderError>> + Send {
        async move {
            let completion = self.complete(request).await?;
            Ok(CompletionStream::from_completion(completion))
        }
    }
}

/// Wire family of an endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    /// `POST /v1/chat/completions`
    OpenAi,
    /// `POST /v1/messages`
    Anthropic,
}

impl ProviderKind {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "openai" | "openai-compatible" | "oai" => Some(Self::OpenAi),
            "anthropic" | "anthropic-compatible" | "claude" => Some(Self::Anthropic),
            _ => None,
        }
    }
}

/// Connection settings shared by both wire families.
#[derive(Debug, Clone)]
pub struct ProviderConfig {
    pub kind: ProviderKind,
    /// Endpoint root, with or without a trailing `/v1`.
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub timeout: Duration,
    /// `anthropic-version` header for the Anthropic wire family.
    pub anthropic_version: String,
}

impl ProviderConfig {
    pub fn new(kind: ProviderKind, base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            kind,
            base_url: base_url.into(),
            api_key: String::new(),
            model: model.into(),
            timeout: DEFAULT_TIMEOUT,
            anthropic_version: DEFAULT_ANTHROPIC_VERSION.to_owned(),
        }
    }

    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = api_key.into();
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// API root: the configured URL, with `/v1` appended once when absent.
    pub fn api_root(&self) -> String {
        let base = self.base_url.trim().trim_end_matches('/');
        if base.ends_with("/v1") {
            base.to_owned()
        } else {
            format!("{base}/v1")
        }
    }
}

/// Failures from a provider call.
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("provider HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("provider returned HTTP {status}: {message}")]
    Api { status: u16, message: String },
    #[error("invalid provider response: {0}")]
    InvalidResponse(String),
    #[error("the request has no messages")]
    EmptyRequest,
    #[error("the provider did not return any text")]
    EmptyReply,
    #[error("provider stream error: {0}")]
    Stream(String),
}

impl ProviderError {
    /// Whether retrying the same request may succeed (network faults,
    /// timeouts, overload/rate limits). Protocol, auth and context-overflow
    /// errors are never retried automatically.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Http(err) => !err.is_builder(),
            Self::Api { status, .. } => {
                matches!(*status, 408 | 409 | 425 | 429 | 500 | 502 | 503 | 504)
            }
            Self::Stream(_) => true,
            Self::InvalidResponse(_) | Self::EmptyRequest | Self::EmptyReply => false,
        }
    }
}

/// HTTP implementation for OpenAI- and Anthropic-compatible endpoints.
#[derive(Debug, Clone)]
pub struct HttpProvider {
    config: ProviderConfig,
    /// Present for the OpenAI wire family; `async-openai` owns its types and
    /// request building.
    openai: Option<openai::OpenAiClient>,
    /// Present for the Anthropic wire family; the official SDK owns its types,
    /// HTTP and SSE parsing.
    anthropic: Option<anthropic::AnthropicClient>,
}

impl HttpProvider {
    pub fn new(config: ProviderConfig) -> Result<Self, ProviderError> {
        // reqwest is built with `rustls-no-provider`; install the workspace's
        // single ring provider before the first TLS connection.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder().timeout(config.timeout).build()?;
        let openai =
            (config.kind == ProviderKind::OpenAi).then(|| openai::client(&config, client.clone()));
        let anthropic = (config.kind == ProviderKind::Anthropic)
            .then(|| anthropic::client(&config))
            .transpose()?;
        Ok(Self {
            config,
            openai,
            anthropic,
        })
    }

    pub fn config(&self) -> &ProviderConfig {
        &self.config
    }

    async fn complete_inner(
        &self,
        request: CompletionRequest,
    ) -> Result<Completion, ProviderError> {
        if request.messages.is_empty() {
            return Err(ProviderError::EmptyRequest);
        }
        match self.config.kind {
            ProviderKind::OpenAi => {
                openai::complete(
                    self.openai.as_ref().expect("OpenAI client is initialized"),
                    request,
                )
                .await
            }
            ProviderKind::Anthropic => {
                anthropic::complete(
                    self.anthropic
                        .as_ref()
                        .expect("Anthropic client is initialized"),
                    request,
                )
                .await
            }
        }
    }
}

impl ChatProvider for HttpProvider {
    fn model(&self) -> &str {
        &self.config.model
    }

    async fn complete(&self, request: CompletionRequest) -> Result<Completion, ProviderError> {
        self.complete_inner(request).await
    }

    async fn complete_stream(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionStream, ProviderError> {
        if request.messages.is_empty() {
            return Err(ProviderError::EmptyRequest);
        }
        match self.config.kind {
            ProviderKind::OpenAi => {
                openai::stream(
                    self.openai.as_ref().expect("OpenAI client is initialized"),
                    request,
                )
                .await
            }
            ProviderKind::Anthropic => {
                anthropic::stream(
                    self.anthropic
                        .as_ref()
                        .expect("Anthropic client is initialized"),
                    request,
                )
                .await
            }
        }
    }
}
