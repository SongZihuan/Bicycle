//! Engine abstraction: llama.cpp / JNI on device, a mock on the desktop.
//!
//! The runner owns one engine and calls it from a dedicated thread; engines
//! are blocking and cooperative (they check `abort` between tokens).

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use bicycle_protocol::{
    config::LoadConfig,
    v1::{ChatMessage, FinishReason, SamplingParams},
};

/// One decoded token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineToken {
    pub token_id: u32,
    pub text: String,
}

/// Final statistics of one generation.
#[derive(Debug, Clone, PartialEq)]
pub struct GenStats {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub ttft_ms: f64,
    pub decode_ms: f64,
    pub finish_reason: FinishReason,
}

/// Facts reported once the prompt is prepared, before the first token.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GenStart {
    /// Tokens in the prompt for this request.
    pub prompt_tokens: u32,
    /// Prompt tokens whose KV cache was reused from the previous generation.
    pub reused_tokens: u32,
}

impl GenStart {
    pub fn kv_reused(&self) -> bool {
        self.reused_tokens > 0
    }
}

/// Engine failures, mapped to protocol error codes by the runner.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EngineError {
    #[error("no model is loaded")]
    NotLoaded,
    #[error("model {0:?} is not installed")]
    ModelMissing(String),
    #[error("generation cancelled")]
    Cancelled,
    #[error("context overflow: prompt has {prompt_tokens} tokens, context holds {n_ctx}")]
    ContextOverflow { prompt_tokens: u32, n_ctx: u32 },
    #[error("unsupported: {0}")]
    Unsupported(&'static str),
    #[error("invalid GBNF grammar")]
    InvalidGrammar,
    #[error("engine error: {0}")]
    Other(String),
}

impl EngineError {
    pub fn code(&self) -> bicycle_protocol::v1::ErrorCode {
        use bicycle_protocol::v1::ErrorCode;
        match self {
            Self::NotLoaded | Self::ModelMissing(_) => ErrorCode::ModelNotPresent,
            Self::Cancelled => ErrorCode::Cancelled,
            Self::ContextOverflow { .. } => ErrorCode::ContextOverflow,
            Self::InvalidGrammar => ErrorCode::Protocol,
            Self::Unsupported(_) | Self::Other(_) => ErrorCode::Internal,
        }
    }

    pub fn retryable(&self) -> bool {
        matches!(self, Self::Other(_))
    }
}

/// Everything an engine needs for one generation, borrowed from the request.
pub struct GenerateInput<'a> {
    pub model_id: &'a str,
    /// Chat session the request belongs to: KV reuse must not cross sessions.
    pub session_id: &'a str,
    pub messages: &'a [ChatMessage],
    pub sampling: &'a SamplingParams,
    pub grammar: Option<&'a str>,
    /// Overrides the chat template stored in the GGUF when set.
    pub chat_template: Option<&'a str>,
}

/// Everything an engine needs for one embedding batch, borrowed from the request.
pub struct EmbedInput<'a> {
    pub model_id: &'a str,
    /// Raw texts; no chat template is applied.
    pub inputs: &'a [String],
}

/// Result of embedding a batch of inputs.
pub struct EmbedStats {
    /// One vector per input, in request order.
    pub embeddings: Vec<Vec<f32>>,
    pub prompt_tokens: u32,
}

/// Backend interface. Implementations: `MockEngine` (desktop tests),
/// `LlamaEngine` (llama.cpp FFI), `RemoteEngine` (Android `:llm` process).
pub trait Engine: Send {
    fn load(&mut self, model_id: &str, config: &LoadConfig) -> Result<(), EngineError>;
    fn unload(&mut self);
    /// Optional post-load warmup (a tiny prefill). Default: nothing to do.
    fn warmup(&mut self) -> Result<(), EngineError> {
        Ok(())
    }
    /// Blocking decode loop; returns when finished, cancelled or failed.
    ///
    /// `on_start` runs once after the prompt is prepared (KV reuse decided)
    /// and before the first token. `on_token` returns `false` to stop early
    /// (consumer gone).
    fn generate(
        &mut self,
        input: GenerateInput<'_>,
        abort: &AtomicBool,
        on_start: &mut dyn FnMut(GenStart),
        on_token: &mut dyn FnMut(EngineToken) -> bool,
    ) -> Result<GenStats, EngineError>;
    /// Embed raw texts with the loaded model. Engines without an embedding
    /// backend reject the request (default).
    fn embed(
        &mut self,
        input: EmbedInput<'_>,
        abort: &AtomicBool,
    ) -> Result<EmbedStats, EngineError> {
        let _ = (input, abort);
        Err(EngineError::Unsupported(
            "this engine has no embedding backend",
        ))
    }
    /// Whether [`Engine::embed`] is implemented.
    fn supports_embed(&self) -> bool {
        false
    }
    fn active_model(&self) -> Option<&str>;
}

/// Deterministic engine for desktop tests: emits a fixed reply.
#[derive(Debug, Clone)]
pub struct MockEngine {
    loaded: Option<String>,
    /// Text pieces emitted by each generation.
    pub reply: Vec<String>,
    /// Delay before each token (tests cancellation with slow replies).
    pub delay: Duration,
    /// When set, every generation fails with this message.
    pub fail_with: Option<String>,
    /// Model id whose load fails.
    pub fail_load: Option<String>,
    /// Delay before a load returns (tests switches racing requests).
    pub load_delay: Duration,
    /// When set, warmup fails after a successful load.
    pub warmup_fails: bool,
    /// Counts `unload` calls; shared with clones so tests can observe them.
    pub unloads: Arc<AtomicU32>,
    /// Options passed to the last successful `load`.
    pub last_load: Arc<Mutex<LoadConfig>>,
}

impl MockEngine {
    pub fn new(reply: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            loaded: None,
            reply: reply.into_iter().map(Into::into).collect(),
            delay: Duration::ZERO,
            fail_with: None,
            fail_load: None,
            load_delay: Duration::ZERO,
            warmup_fails: false,
            unloads: Arc::new(AtomicU32::new(0)),
            last_load: Arc::new(Mutex::new(LoadConfig::default())),
        }
    }

    pub fn slow(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    pub fn failing(mut self, message: impl Into<String>) -> Self {
        self.fail_with = Some(message.into());
        self
    }

    /// Fail loading `model_id` (other models still load).
    pub fn failing_load(mut self, model_id: impl Into<String>) -> Self {
        self.fail_load = Some(model_id.into());
        self
    }

    /// Block inside `load` for `delay`.
    pub fn slow_load(mut self, delay: Duration) -> Self {
        self.load_delay = delay;
        self
    }

    /// Fail warmup after a successful load.
    pub fn failing_warmup(mut self) -> Self {
        self.warmup_fails = true;
        self
    }
}

impl Default for MockEngine {
    fn default() -> Self {
        Self::new(["Hello", " from", " mock", "!"])
    }
}

impl Engine for MockEngine {
    fn load(&mut self, model_id: &str, config: &LoadConfig) -> Result<(), EngineError> {
        if !self.load_delay.is_zero() {
            std::thread::sleep(self.load_delay);
        }
        if self.fail_load.as_deref() == Some(model_id) {
            self.loaded = None;
            return Err(EngineError::ModelMissing(model_id.to_owned()));
        }
        self.loaded = Some(model_id.to_owned());
        *self.last_load.lock().expect("last load poisoned") = config.clone();
        Ok(())
    }

    fn unload(&mut self) {
        self.loaded = None;
        self.unloads.fetch_add(1, Ordering::Relaxed);
    }

    fn warmup(&mut self) -> Result<(), EngineError> {
        if self.warmup_fails {
            return Err(EngineError::Other("warmup failed".into()));
        }
        Ok(())
    }

    fn generate(
        &mut self,
        input: GenerateInput<'_>,
        abort: &AtomicBool,
        on_start: &mut dyn FnMut(GenStart),
        on_token: &mut dyn FnMut(EngineToken) -> bool,
    ) -> Result<GenStats, EngineError> {
        let loaded = self.loaded.as_deref().ok_or(EngineError::NotLoaded)?;
        if loaded != input.model_id {
            return Err(EngineError::ModelMissing(input.model_id.to_owned()));
        }
        if let Some(message) = &self.fail_with {
            return Err(EngineError::Other(message.clone()));
        }

        let max_tokens = if input.sampling.max_tokens == 0 {
            u32::MAX
        } else {
            input.sampling.max_tokens
        };
        let prompt_tokens: u32 = input
            .messages
            .iter()
            .map(|m| m.content.len() as u32 / 4 + 1)
            .sum::<u32>()
            .max(1);
        on_start(GenStart {
            prompt_tokens,
            reused_tokens: 0,
        });

        let start = Instant::now();
        let mut ttft_ms = None;
        let mut completion_tokens = 0u32;
        for (index, piece) in self.reply.iter().enumerate() {
            if completion_tokens >= max_tokens {
                break;
            }
            if abort.load(Ordering::Relaxed) {
                return Err(EngineError::Cancelled);
            }
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            if abort.load(Ordering::Relaxed) {
                return Err(EngineError::Cancelled);
            }
            completion_tokens += 1;
            ttft_ms.get_or_insert(start.elapsed().as_secs_f64() * 1000.0);
            let keep = on_token(EngineToken {
                token_id: index as u32,
                text: piece.clone(),
            });
            if !keep {
                return Err(EngineError::Cancelled);
            }
        }

        let finished_by_length = completion_tokens >= max_tokens;
        Ok(GenStats {
            prompt_tokens,
            completion_tokens,
            ttft_ms: ttft_ms.unwrap_or(0.0),
            decode_ms: start.elapsed().as_secs_f64() * 1000.0,
            finish_reason: if finished_by_length {
                FinishReason::Length
            } else {
                FinishReason::Stop
            },
        })
    }

    fn embed(
        &mut self,
        input: EmbedInput<'_>,
        abort: &AtomicBool,
    ) -> Result<EmbedStats, EngineError> {
        let loaded = self.loaded.as_deref().ok_or(EngineError::NotLoaded)?;
        if loaded != input.model_id {
            return Err(EngineError::ModelMissing(input.model_id.to_owned()));
        }
        let mut embeddings = Vec::with_capacity(input.inputs.len());
        let mut prompt_tokens = 0u32;
        for text in input.inputs {
            if abort.load(Ordering::Relaxed) {
                return Err(EngineError::Cancelled);
            }
            prompt_tokens += (text.len() as u32 / 4 + 1).max(1);
            // Deterministic 8-dim pseudo-embedding so tests can assert exact
            // values without a real model.
            let mut slots = [0u32; 8];
            for (index, byte) in text.bytes().enumerate() {
                let hash = (byte as u32).wrapping_mul(0x0100_0193) ^ index as u32;
                slots[index % 8] = slots[index % 8].wrapping_add(hash);
            }
            embeddings.push(
                slots
                    .iter()
                    .map(|&value| (value % 2000) as f32 / 1000.0 - 1.0)
                    .collect(),
            );
        }
        Ok(EmbedStats {
            embeddings,
            prompt_tokens,
        })
    }

    fn supports_embed(&self) -> bool {
        true
    }

    fn active_model(&self) -> Option<&str> {
        self.loaded.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;

    fn load_config(n_ctx: u32) -> LoadConfig {
        LoadConfig {
            n_ctx,
            ..LoadConfig::default()
        }
    }

    fn input() -> GenerateInput<'static> {
        // Leak-free defaults for the test: static slices.
        static MESSAGES: std::sync::OnceLock<Vec<ChatMessage>> = std::sync::OnceLock::new();
        static SAMPLING: std::sync::OnceLock<SamplingParams> = std::sync::OnceLock::new();
        let messages = MESSAGES.get_or_init(|| {
            vec![ChatMessage {
                role: "user".into(),
                content: "hi".into(),
            }]
        });
        let sampling = SAMPLING.get_or_init(SamplingParams::default);
        GenerateInput {
            model_id: "m",
            session_id: "s1",
            messages,
            sampling,
            grammar: None,
            chat_template: None,
        }
    }

    #[test]
    fn mock_requires_loaded_model() {
        let mut engine = MockEngine::default();
        let abort = AtomicBool::new(false);
        let err = engine
            .generate(input(), &abort, &mut |_| {}, &mut |_| true)
            .unwrap_err();
        assert_eq!(err, EngineError::NotLoaded);

        engine.load("m", &load_config(4096)).unwrap();
        let stats = engine
            .generate(input(), &abort, &mut |_| {}, &mut |_| true)
            .unwrap();
        assert_eq!(stats.completion_tokens, 4);
        assert_eq!(stats.finish_reason, FinishReason::Stop);
    }

    #[test]
    fn mock_respects_max_tokens() {
        let mut engine = MockEngine::default();
        engine.load("m", &load_config(4096)).unwrap();
        let abort = AtomicBool::new(false);
        let mut sampling = SamplingParams::default();
        sampling.max_tokens = 2;
        let messages = vec![ChatMessage {
            role: "user".into(),
            content: "hi".into(),
        }];
        let input = GenerateInput {
            model_id: "m",
            session_id: "s1",
            messages: &messages,
            sampling: &sampling,
            grammar: None,
            chat_template: None,
        };
        let stats = engine
            .generate(input, &abort, &mut |_| {}, &mut |_| true)
            .unwrap();
        assert_eq!(stats.completion_tokens, 2);
        assert_eq!(stats.finish_reason, FinishReason::Length);
    }

    #[test]
    fn abort_stops_generation() {
        let mut engine = MockEngine::default().slow(Duration::from_millis(5));
        engine.load("m", &load_config(4096)).unwrap();
        let abort = AtomicBool::new(false);
        let mut seen = 0;
        let result = engine.generate(input(), &abort, &mut |_| {}, &mut |_| {
            seen += 1;
            abort.store(true, Ordering::Relaxed);
            true
        });
        assert_eq!(result.unwrap_err(), EngineError::Cancelled);
        assert_eq!(seen, 1);
    }

    #[test]
    fn consumer_gone_stops_generation() {
        let mut engine = MockEngine::default();
        engine.load("m", &load_config(4096)).unwrap();
        let abort = AtomicBool::new(false);
        let result = engine.generate(input(), &abort, &mut |_| {}, &mut |_| false);
        assert_eq!(result.unwrap_err(), EngineError::Cancelled);
    }
}
