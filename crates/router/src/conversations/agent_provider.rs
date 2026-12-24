//! Bridge from `bicycle-llm`'s [`ChatProvider`] trait onto the router's own
//! worker inference pipeline.
//!
//! Desktop session turns run on the embedded `Agent` loop; its model calls go
//! straight through [`chat::dispatch_chat_with_sampling`] and [`chat::next_event`]
//! instead of an HTTP round-trip to our own `/v1` port. Placement, scheduler
//! affinity, metrics and drop-to-stop cancellation all behave identically to a
//! native router generation.

use std::sync::{Arc, Mutex};

use bicycle_llm::provider::{
    ChatProvider, Completion, CompletionRequest, CompletionStream, FinishReason, ProviderError,
    StreamEvent, Usage,
};
use bicycle_protocol::v1::{ChatMessage, GenerateRequest, SamplingParams};
use tokio::sync::mpsc;

use bicycle_protocol::v1::ErrorCode;

use crate::{
    control::{nodes::scheduler::RouteError, nodes::worker_link::LinkError},
    inference::{
        InferenceContext,
        chat::{self, ChatError, PumpEvent},
    },
};

/// Placement facts reported by the worker once prefill starts.
#[derive(Debug, Clone)]
pub struct PlacementNotice {
    pub request_id: String,
    pub device_id: String,
    pub model_id: String,
    pub prompt_tokens: u32,
}

/// Token counters of the most recent streamed (user-answer) model call.
#[derive(Debug, Clone, Default)]
pub struct MainCallStats {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub finish_reason: String,
    pub device_id: String,
}

/// A `bicycle-llm` provider that dispatches directly onto router workers.
pub struct WorkerChatProvider {
    inference: InferenceContext,
    model_id: String,
    session_id: String,
    overrides: chat::SamplingOverrides,
    fallback: SamplingParams,
    /// Reports worker placement to the session event pump (never blocks).
    notice_tx: Arc<Mutex<Option<mpsc::UnboundedSender<PlacementNotice>>>>,
    /// Token usage of the last streamed model call (drives `finished` SSE).
    stats: Arc<Mutex<MainCallStats>>,
}

impl WorkerChatProvider {
    pub fn new(
        inference: InferenceContext,
        model_id: String,
        session_id: String,
        overrides: chat::SamplingOverrides,
        notice_tx: mpsc::UnboundedSender<PlacementNotice>,
        stats: Arc<Mutex<MainCallStats>>,
    ) -> Self {
        let api = &inference.config.api;
        let fallback = SamplingParams {
            temperature: api.sampling.temperature,
            top_p: api.sampling.top_p,
            top_k: api.sampling.top_k,
            repeat_penalty: api.sampling.repeat_penalty,
            seed: 0,
            max_tokens: api.default_max_tokens,
        };
        Self {
            inference,
            model_id,
            session_id,
            overrides,
            fallback,
            notice_tx: Arc::new(Mutex::new(Some(notice_tx))),
            stats,
        }
    }

    /// Attach a reused session provider to a new turn's channels and reset
    /// token stats so the new turn reports fresh usage.
    pub fn rebind(
        &mut self,
        notice_tx: mpsc::UnboundedSender<PlacementNotice>,
        stats: Arc<Mutex<MainCallStats>>,
    ) {
        if let Ok(mut slot) = self.notice_tx.lock() {
            *slot = Some(notice_tx);
        }
        self.stats = stats;
        if let Ok(mut guard) = self.stats.lock() {
            *guard = MainCallStats::default();
        }
    }

    fn timeouts(&self) -> (std::time::Duration, std::time::Duration) {
        let api = &self.inference.config.api;
        (
            std::time::Duration::from_secs(api.ttft_timeout_secs.max(1)),
            std::time::Duration::from_secs(api.token_timeout_secs.max(1)),
        )
    }

    fn to_worker_request(&self, request: &CompletionRequest, main_turn: bool) -> GenerateRequest {
        let overrides = &self.overrides;
        let fb = &self.fallback;
        // Main turns carry Agent-clamped max_tokens / temperature; auxiliary
        // digest / map-reduce calls cap max_tokens at their own budget so a
        // large user `max_tokens` never bloats a session summary.
        let (max_tokens, temperature) = if main_turn {
            (request.max_tokens.max(1), request.temperature)
        } else {
            (
                request
                    .max_tokens
                    .min(overrides.max_tokens.unwrap_or(fb.max_tokens))
                    .max(1),
                request.temperature,
            )
        };
        // Honor per-request model overrides so the agent loop can escalate
        // mid-turn from the SLM to a stronger LLM. KV cache reuse on the worker
        // checks (session_id, model_id), so switching models is safe.
        let model_id = if request.model.trim().is_empty() {
            self.model_id.clone()
        } else {
            request.model.clone()
        };
        GenerateRequest {
            session_id: self.session_id.clone(),
            model_id,
            messages: request
                .messages
                .iter()
                .map(|m| ChatMessage {
                    role: m.role.as_str().to_owned(),
                    content: m.content.clone(),
                })
                .collect(),
            sampling: Some(SamplingParams {
                temperature,
                top_p: overrides.top_p.unwrap_or(fb.top_p),
                top_k: overrides.top_k.unwrap_or(fb.top_k),
                repeat_penalty: overrides.repeat_penalty.unwrap_or(fb.repeat_penalty),
                seed: overrides.seed.unwrap_or(fb.seed),
                max_tokens,
            }),
            grammar_gbnf: request.grammar_gbnf.clone().unwrap_or_default(),
            chat_template_override: String::new(),
        }
    }
}

fn map_usage(usage: bicycle_protocol::openai::Usage) -> Usage {
    Usage::new(usage.prompt_tokens, usage.completion_tokens)
}

fn map_finish(reason: bicycle_protocol::openai::FinishReason) -> FinishReason {
    use bicycle_protocol::openai::{FinishReason as O, finish_reason_name};
    match reason {
        O::Stop => FinishReason::Stop,
        O::Length => FinishReason::Length,
        O::ToolCalls => FinishReason::ToolCalls,
        other => FinishReason::Other(finish_reason_name(other).to_owned()),
    }
}

fn chat_error_http_status(err: &ChatError) -> u16 {
    match err {
        ChatError::Worker { code, .. } => match ErrorCode::try_from(*code) {
            Ok(ErrorCode::ContextOverflow | ErrorCode::Protocol) => 400,
            Ok(ErrorCode::ModelNotPresent) => 404,
            Ok(ErrorCode::QueueFull) => 429,
            _ => 503,
        },
        ChatError::Route(
            RouteError::NoWorkerForModel(_)
            | RouteError::AllWorkersUnhealthy(_)
            | RouteError::AllWorkersBusy(_),
        ) => 503,
        ChatError::Link(LinkError::Offline(_)) => 404,
        ChatError::Link(LinkError::Busy(_)) => 429,
        ChatError::Load(_) => 503,
        ChatError::LoadTimeout | ChatError::Timeout => 504,
        ChatError::Disconnected => 502,
    }
}

fn dispatch_error(err: ChatError) -> ProviderError {
    let status = chat_error_http_status(&err);
    let message = match &err {
        ChatError::Timeout => {
            "the worker did not answer in time (model load, queue or prefill timed out)".to_owned()
        }
        ChatError::LoadTimeout => {
            "the worker did not answer in time (model switch timed out)".to_owned()
        }
        _ => err.to_string(),
    };
    ProviderError::Api { status, message }
}

impl ChatProvider for WorkerChatProvider {
    fn model(&self) -> &str {
        &self.model_id
    }

    async fn complete(&self, request: CompletionRequest) -> Result<Completion, ProviderError> {
        if request.messages.is_empty() {
            return Err(ProviderError::EmptyRequest);
        }
        let gen_request = self.to_worker_request(&request, false);
        let dispatched = chat::dispatch_chat_with_sampling(
            &self.inference,
            &self.session_id,
            &gen_request,
            &self.overrides,
        )
        .await
        .map_err(dispatch_error)?;
        let mut generation = dispatched.generation;
        let (ttft, token_timeout) = self.timeouts();
        let aggregated = chat::aggregate(&mut generation, None, ttft, token_timeout)
            .await
            .map_err(|err| match &err {
                chat::AggregateError::Timeout { .. } => ProviderError::Api {
                    status: 504,
                    message: format!("{err} (auxiliary prefill or generation timed out)"),
                },
                chat::AggregateError::Disconnected { .. } => ProviderError::Api {
                    status: 502,
                    message: err.to_string(),
                },
                chat::AggregateError::Worker { .. } => ProviderError::Api {
                    status: 503,
                    message: err.to_string(),
                },
            })?;
        Ok(Completion {
            text: aggregated.text,
            usage: aggregated.usage.map(map_usage).unwrap_or_default(),
            finish: map_finish(aggregated.finish),
        })
    }

    async fn complete_stream(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionStream, ProviderError> {
        if request.messages.is_empty() {
            return Err(ProviderError::EmptyRequest);
        }
        let gen_request = self.to_worker_request(&request, true);
        let actual_model_id = gen_request.model_id.clone();
        let dispatched = chat::dispatch_chat_with_sampling(
            &self.inference,
            &self.session_id,
            &gen_request,
            &self.overrides,
        )
        .await
        .map_err(dispatch_error)?;
        let device_id = dispatched.device_id.clone();
        let mut generation = dispatched.generation;
        let request_id = generation.request_id.clone();
        let model_id = actual_model_id;
        let (ttft, token_timeout) = self.timeouts();
        let notice_tx = self.notice_tx.clone();
        let stats = Arc::clone(&self.stats);

        let (tx, rx) = mpsc::channel::<Result<StreamEvent, ProviderError>>(64);
        tokio::spawn(async move {
            // Keep `generation` in this task scope: dropping it on early exit
            // (client disconnect or dropped receiver) sends Stop to the worker.
            let mut timeout = ttft;
            let mut saw_token = false;
            let mut emitted_tokens = 0usize;
            loop {
                let event = tokio::select! {
                    biased;
                    // Client dropped the stream: exit now so `generation`
                    // drops and sends Stop to the worker immediately.
                    _ = tx.closed() => break,
                    event = chat::next_event(&mut generation, timeout) => event,
                };
                match event {
                    PumpEvent::Started { prompt_tokens } => {
                        // `Started` is emitted before prefill finishes; keep the
                        // TTFT budget until the first real token arrives.
                        if let Ok(slot) = notice_tx.lock()
                            && let Some(sender) = slot.as_ref()
                        {
                            let _ = sender.send(PlacementNotice {
                                request_id: request_id.clone(),
                                device_id: device_id.clone(),
                                model_id: model_id.clone(),
                                prompt_tokens,
                            });
                        }
                        if let Ok(mut guard) = stats.lock() {
                            guard.device_id = device_id.clone();
                        }
                    }
                    PumpEvent::Token(text) => {
                        timeout = token_timeout;
                        saw_token = true;
                        emitted_tokens += 1;
                        if tx.send(Ok(StreamEvent::Text(text))).await.is_err() {
                            break;
                        }
                    }
                    PumpEvent::Finished { usage, finish } => {
                        let finish_reason =
                            bicycle_protocol::openai::finish_reason_name(finish).to_owned();
                        if let Ok(mut guard) = stats.lock() {
                            guard.prompt_tokens = usage.prompt_tokens;
                            guard.completion_tokens = usage.completion_tokens;
                            guard.finish_reason = finish_reason;
                            guard.device_id = device_id.clone();
                        }
                        let _ = tx
                            .send(Ok(StreamEvent::Finished {
                                usage: map_usage(usage),
                                finish: map_finish(finish),
                            }))
                            .await;
                        break;
                    }
                    PumpEvent::Failed { code, message } => {
                        let _ = tx
                            .send(Err(ProviderError::Api {
                                status: code.clamp(100, 599) as u16,
                                message,
                            }))
                            .await;
                        break;
                    }
                    PumpEvent::Timeout => {
                        let detail = if saw_token {
                            format!(
                                "token stream stalled for {}s after {emitted_tokens} tokens",
                                token_timeout.as_secs()
                            )
                        } else {
                            format!("prefill or first token exceeded {}s", ttft.as_secs())
                        };
                        let _ = tx
                            .send(Err(ProviderError::Api {
                                status: 504,
                                message: format!("the worker did not answer in time ({detail})"),
                            }))
                            .await;
                        break;
                    }
                    PumpEvent::Disconnected => {
                        let _ = tx
                            .send(Err(ProviderError::Stream(
                                "the worker connection closed".to_owned(),
                            )))
                            .await;
                        break;
                    }
                }
            }
            // Dropping `tx` closes the stream; dropping `generation` stops the
            // worker request if it is still running.
            drop(tx);
            drop(generation);
        });

        Ok(CompletionStream::from_receiver(rx))
    }
}
