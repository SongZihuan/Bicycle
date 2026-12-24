//! Model invocation: place a chat request on a worker, start its generation
//! and record the turn.
//!
//! This is the only place that combines routing, model loading, dispatch and
//! history persistence; the HTTP surfaces (`/v1` and `/ui`) stay thin.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use crate::inference::InferenceContext;
use crate::{
    control::nodes::scheduler::{RouteError, RouteRequest},
    control::nodes::worker_link::{Generation, LinkError, RequestKind},
    conversations::store::{MessageMeta, MessageStatus, SessionStore},
};
use bicycle_protocol::{
    openai::{self, FinishReason as OpenAiFinish, Stop, Usage},
    v1::{
        BusyPolicy, ChatMessage, ErrorCode, FinishReason, GenerateRequest, RequestError,
        SamplingParams, SwitchPhase, SwitchRequest, gen_event, router_message, worker_message,
    },
};

/// How many stored messages are replayed as context per request.
pub const MAX_HISTORY_MESSAGES: usize = 20;
/// How long a model switch may take before the request gives up.
pub const MODEL_SWITCH_TIMEOUT: Duration = Duration::from_secs(120);
/// Extra placements after the first one fails before the first token.
pub const MAX_PLACEMENT_RETRIES: usize = 1;
/// How many times a prompt may be trimmed when it overflows the context.
pub const MAX_CONTEXT_TRIMS: usize = 2;

/// Prompt budget left after the model's answer and safety framing.
///
/// Every HTTP surface uses this so a long replayed session cannot overflow a
/// phone's context before the worker gets a chance to trim it.
pub fn history_budget(default_ctx: u32, max_tokens: u32) -> usize {
    (default_ctx as usize)
        .saturating_sub(max_tokens as usize)
        .saturating_sub(256)
        .max(256)
}

/// Fit replayed history into a prompt budget.
///
/// Leading system messages are kept (truncated only when they alone exceed a
/// third of the budget). The newest turns are then kept until the budget is
/// full; the very latest turn is always represented, truncated if necessary.
/// This is the router-side use of the `bicycle-llm` context layer: small
/// models should never receive an unbounded transcript.
pub fn fit_messages(mut messages: Vec<ChatMessage>, budget_tokens: usize) -> Vec<ChatMessage> {
    use bicycle_llm::context::{estimate_tokens, truncate_to_tokens};

    if budget_tokens == 0 || messages.is_empty() {
        return messages;
    }
    let split = messages
        .iter()
        .position(|message| message.role != "system")
        .unwrap_or(messages.len());
    let tail = messages.split_off(split);
    let mut system = messages;
    let system_budget = (budget_tokens / 3).max(32);
    let mut used = 0usize;
    for message in &mut system {
        let tokens = estimate_tokens(&message.content) + 4;
        if used + tokens > system_budget {
            message.content =
                truncate_to_tokens(&message.content, system_budget.saturating_sub(used + 4));
        }
        used = used.saturating_add(estimate_tokens(&message.content) + 4);
    }

    let mut kept = Vec::new();
    for mut message in tail.into_iter().rev() {
        let tokens = estimate_tokens(&message.content) + 4;
        if kept.is_empty() {
            let room = budget_tokens.saturating_sub(used);
            if tokens > room {
                message.content = truncate_to_tokens(&message.content, room.saturating_sub(4));
            }
            used = used.saturating_add(estimate_tokens(&message.content) + 4);
            kept.push(message);
            continue;
        }
        if used.saturating_add(tokens) > budget_tokens {
            break;
        }
        used = used.saturating_add(tokens);
        kept.push(message);
    }
    kept.reverse();
    system.extend(kept);
    system
}

/// A generation that has produced at least one frame, and its worker.
pub struct Dispatched {
    pub generation: Generation,
    pub device_id: String,
}

/// Why placing a request failed.
#[derive(Debug, thiserror::Error)]
pub enum ChatError {
    #[error(transparent)]
    Route(#[from] RouteError),
    #[error(transparent)]
    Link(#[from] LinkError),
    #[error("{message}")]
    Worker { code: i32, message: String },
    #[error("{0}")]
    Load(String),
    #[error("loading the model timed out")]
    LoadTimeout,
    #[error("the worker did not answer in time")]
    Timeout,
    #[error("the worker connection closed")]
    Disconnected,
}

/// Route a generation and return it once the worker has really started.
///
/// Before the first token the request may be re-placed once on another worker,
/// or re-sent after trimming history that no longer fits the context. After
/// the first token there is no retry: the partial answer is returned instead.
pub async fn dispatch_chat(
    ctx: &InferenceContext,
    session_id: &str,
    request: &GenerateRequest,
) -> Result<Dispatched, ChatError> {
    dispatch_chat_with(ctx, session_id, request, None).await
}

/// Like [`dispatch_chat`], but prefers `preferred_device` for placement when
/// that worker is capable and healthy (a routing rule's node hint). The
/// scheduler falls back to normal placement when it is not.
pub async fn dispatch_chat_with(
    ctx: &InferenceContext,
    session_id: &str,
    request: &GenerateRequest,
    preferred_device: Option<&str>,
) -> Result<Dispatched, ChatError> {
    dispatch_chat_inner(ctx, session_id, request, preferred_device, None).await
}

/// Per-field sampling overrides from the console composer. A field left
/// `None` falls back to the target device's reported default sampling, and
/// then to the router defaults.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SamplingOverrides {
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    pub top_k: Option<u32>,
    pub max_tokens: Option<u32>,
    pub repeat_penalty: Option<f32>,
    pub seed: Option<u64>,
}

/// Fill unset sampling fields from device defaults, then router defaults.
pub fn resolve_sampling(
    overrides: &SamplingOverrides,
    device: Option<&SamplingParams>,
    fallback: &SamplingParams,
) -> SamplingParams {
    SamplingParams {
        temperature: overrides
            .temperature
            .or(device.map(|d| d.temperature))
            .unwrap_or(fallback.temperature),
        top_p: overrides
            .top_p
            .or(device.map(|d| d.top_p))
            .unwrap_or(fallback.top_p),
        top_k: overrides
            .top_k
            .or(device.map(|d| d.top_k))
            .unwrap_or(fallback.top_k),
        max_tokens: overrides
            .max_tokens
            .or(device.map(|d| d.max_tokens))
            .unwrap_or(fallback.max_tokens),
        repeat_penalty: overrides
            .repeat_penalty
            .or(device.map(|d| d.repeat_penalty))
            .unwrap_or(fallback.repeat_penalty),
        seed: overrides
            .seed
            .or(device.map(|d| d.seed))
            .unwrap_or(fallback.seed),
    }
}

/// Like [`dispatch_chat`], but fills unset sampling fields per target device.
pub async fn dispatch_chat_with_sampling(
    ctx: &InferenceContext,
    session_id: &str,
    request: &GenerateRequest,
    overrides: &SamplingOverrides,
) -> Result<Dispatched, ChatError> {
    dispatch_chat_inner(ctx, session_id, request, None, Some(overrides)).await
}

async fn dispatch_chat_inner(
    ctx: &InferenceContext,
    session_id: &str,
    request: &GenerateRequest,
    preferred_device: Option<&str>,
    overrides: Option<&SamplingOverrides>,
) -> Result<Dispatched, ChatError> {
    let router_sampling = SamplingParams {
        temperature: ctx.config.api.sampling.temperature,
        top_p: ctx.config.api.sampling.top_p,
        top_k: ctx.config.api.sampling.top_k,
        repeat_penalty: ctx.config.api.sampling.repeat_penalty,
        seed: 0,
        max_tokens: ctx.config.api.default_max_tokens,
    };
    // Local copy: context-overflow recovery may trim the prompt.
    let mut request = request.clone();
    let model_id = request.model_id.clone();
    let mut excluded: Vec<String> = Vec::new();
    let mut attempts = 0usize;
    let mut trims = 0usize;
    // Why the previous placement failed: if the retry cannot be placed either
    // (the only worker is excluded), this is the error worth reporting, not
    // "no worker has the model".
    let mut first_error: Option<ChatError> = None;
    // Cold-start model switches exclude the worker from routing until the
    // switch finishes; concurrent requests for that model wait for the load
    // instead of failing 503 immediately.
    let switch_wait_budget =
        Duration::from_secs(ctx.config.api.ttft_timeout_secs.max(1)).min(MODEL_SWITCH_TIMEOUT);
    let mut switch_wait_deadline: Option<Instant> = None;

    loop {
        let routed = {
            let mut scheduler = ctx.scheduler.lock().await;
            match scheduler.route_and_hold_switch(
                &RouteRequest {
                    session_id: session_id.to_owned(),
                    model_id: model_id.clone(),
                    preferred_device: preferred_device.map(str::to_owned),
                },
                &excluded,
            ) {
                Ok((decision, switch)) => {
                    // Reserve under the same lock so concurrent requests see it.
                    let lease = scheduler.reserve(&decision.device_id);
                    Ok((decision, switch, lease))
                }
                Err(err) => Err(err),
            }
        };
        let (decision, switch, lease) = match routed {
            Ok(placed) => placed,
            Err(err) => {
                if matches!(&err, RouteError::AllWorkersBusy(_)) && excluded.is_empty() {
                    let now = Instant::now();
                    let deadline =
                        *switch_wait_deadline.get_or_insert_with(|| now + switch_wait_budget);
                    if now < deadline {
                        tokio::time::sleep(
                            deadline
                                .saturating_duration_since(now)
                                .min(Duration::from_millis(100)),
                        )
                        .await;
                        continue;
                    }
                }
                return Err(first_error.unwrap_or(ChatError::Route(err)));
            }
        };
        let device_id = decision.device_id.clone();

        if decision.needs_load {
            // The guard keeps the worker out of routing for the whole load
            // and releases it even if this request is cancelled mid-load.
            let result = {
                let _switch = switch;
                ensure_model_ready(ctx, &device_id, &model_id).await
            };
            if let Err(err) = result {
                excluded.push(device_id);
                ctx.scheduler.lock().await.release_session(session_id);
                if no_retry_left(&mut attempts) {
                    return Err(err);
                }
                first_error = Some(err);
                continue;
            }
        }

        let mut outbound = request.clone();
        if let Some(overrides) = overrides {
            let device_defaults = ctx.workers.default_sampling(&device_id).await;
            outbound.sampling = Some(resolve_sampling(
                overrides,
                device_defaults.as_ref(),
                &router_sampling,
            ));
        }
        let mut generation = match ctx
            .workers
            .dispatch(
                &device_id,
                RequestKind::Generate,
                router_message::Body::Generate(outbound),
            )
            .await
        {
            Ok(generation) => generation,
            Err(err) => {
                excluded.push(device_id);
                ctx.scheduler.lock().await.release_session(session_id);
                let err = ChatError::Link(err);
                if no_retry_left(&mut attempts) {
                    return Err(err);
                }
                first_error = Some(err);
                continue;
            }
        };
        // The lease lives with the generation and is released when it ends.
        if let Some(lease) = lease {
            generation.hold(lease);
        }

        match wait_for_first_frame(&mut generation, ctx.config.api.ttft_timeout_secs).await {
            Ok(()) => {
                return Ok(Dispatched {
                    generation,
                    device_id,
                });
            }
            Err(err) => {
                if let ChatError::Worker { code, .. } = &err
                    && *code == ErrorCode::ContextOverflow as i32
                    && trims < MAX_CONTEXT_TRIMS
                    && trim_oldest(&mut request.messages)
                {
                    trims += 1;
                    tracing::warn!(
                        trims,
                        "prompt overflows the context; trimmed old messages and retrying"
                    );
                    // The worker did no prefill, so it stays eligible.
                    continue;
                }
                excluded.push(device_id);
                ctx.scheduler.lock().await.release_session(session_id);
                // Dropping the generation sends Stop to the worker.
                if no_retry_left(&mut attempts) {
                    return Err(err);
                }
                first_error = Some(err);
            }
        }
    }
}

/// Count one placement attempt; true when no retry is left.
fn no_retry_left(attempts: &mut usize) -> bool {
    *attempts += 1;
    *attempts > MAX_PLACEMENT_RETRIES
}

/// Drop the oldest non-system messages, keeping the newest one.
///
/// Returns `false` when only one non-system message is left (nothing to do).
fn trim_oldest(messages: &mut Vec<ChatMessage>) -> bool {
    let first = messages
        .iter()
        .position(|message| message.role != "system")
        .unwrap_or(messages.len());
    let rest = messages.len() - first;
    if rest <= 1 {
        return false;
    }
    let drop = (rest / 2).max(1);
    messages.drain(first..first + drop);
    // A leading assistant reply without its user message confuses templates.
    if messages
        .get(first)
        .is_some_and(|message| message.role == "assistant")
    {
        messages.remove(first);
    }
    true
}

/// Read frames until the generation is provably past its start.
///
/// `Started` alone does not prove it: a retryable failure right after it still
/// belongs to placement. Buffered frames are put back on success.
async fn wait_for_first_frame(
    generation: &mut Generation,
    ttft_secs: u64,
) -> Result<(), ChatError> {
    enum Seen {
        Retry(RequestError),
        Overflow(RequestError),
        Ready,
        Continue,
    }

    let deadline = Instant::now() + Duration::from_secs(ttft_secs.max(1));
    let mut buffered = Vec::new();
    let outcome = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break Err(ChatError::Timeout);
        }
        let frame = match tokio::time::timeout(left, generation.next()).await {
            Err(_) => break Err(ChatError::Timeout),
            Ok(None) => break Err(ChatError::Disconnected),
            Ok(Some(frame)) => frame,
        };
        let seen = match &frame.body {
            Some(worker_message::Body::GenEvent(event)) => match &event.event {
                Some(gen_event::Event::Token(_)) | Some(gen_event::Event::Finished(_)) => {
                    Seen::Ready
                }
                // The caller trims history and retries on the same worker.
                Some(gen_event::Event::Error(err))
                    if err.code == ErrorCode::ContextOverflow as i32 =>
                {
                    Seen::Overflow(err.clone())
                }
                Some(gen_event::Event::Error(err)) if err.retryable => Seen::Retry(err.clone()),
                // Fatal errors belong to the caller: the stream surfaces them.
                Some(gen_event::Event::Error(_)) => Seen::Ready,
                _ => Seen::Continue,
            },
            Some(worker_message::Body::Error(err)) if err.retryable => Seen::Retry(err.clone()),
            Some(worker_message::Body::Error(_)) => Seen::Ready,
            _ => Seen::Continue,
        };
        match seen {
            Seen::Retry(err) | Seen::Overflow(err) => {
                break Err(ChatError::Worker {
                    code: err.code,
                    message: err.message,
                });
            }
            Seen::Ready => {
                buffered.push(frame);
                break Ok(());
            }
            Seen::Continue => buffered.push(frame),
        }
    };

    for frame in buffered.into_iter().rev() {
        generation.put_back(frame);
    }
    outcome
}

/// Load `model_id` on `device_id` when it is only present on disk.
///
/// The caller must hold a [`SwitchGuard`](crate::control::nodes::scheduler::SwitchGuard) for
/// the worker: this function only performs the switch, so the reservation
/// cannot leak when the request is cancelled.
pub async fn ensure_model_ready(
    ctx: &InferenceContext,
    device_id: &str,
    model_id: &str,
) -> Result<(), ChatError> {
    load_model_on_worker(ctx, device_id, model_id).await
}

async fn load_model_on_worker(
    ctx: &InferenceContext,
    device_id: &str,
    model_id: &str,
) -> Result<(), ChatError> {
    // Use the model's catalog default context (bounded by n_ctx_max) instead
    // of 0, which made the worker inherit a previous model's context or the
    // engine's hardcoded fallback.
    let n_ctx = ctx
        .repo
        .load_n_ctx(model_id, None, ctx.config.worker.default_ctx);
    let mut generation = ctx
        .workers
        .dispatch(
            device_id,
            RequestKind::Switch,
            router_message::Body::Switch(SwitchRequest {
                model_id: model_id.to_owned(),
                // Wait for in-flight work instead of killing other sessions.
                on_busy: BusyPolicy::Queue as i32,
                auto_sync: false,
                n_ctx,
            }),
        )
        .await?;

    loop {
        let frame = match tokio::time::timeout(MODEL_SWITCH_TIMEOUT, generation.next()).await {
            Err(_) => return Err(ChatError::LoadTimeout),
            Ok(None) => return Err(ChatError::Disconnected),
            Ok(Some(frame)) => frame,
        };
        match frame.body {
            Some(worker_message::Body::SwitchEvent(event)) => {
                match SwitchPhase::try_from(event.phase) {
                    Ok(SwitchPhase::Ready) => {
                        mark_worker_model(ctx, device_id, Some(&event.model_id)).await;
                        return Ok(());
                    }
                    Ok(SwitchPhase::Failed) => {
                        let message = if event.error.is_empty() {
                            format!("failed to load `{model_id}`")
                        } else {
                            event.error
                        };
                        return Err(ChatError::Load(message));
                    }
                    _ => {}
                }
            }
            Some(worker_message::Body::Error(err)) => {
                return Err(ChatError::Worker {
                    code: err.code,
                    message: err.message,
                });
            }
            _ => {}
        }
    }
}

/// Keep the connection status and the scheduler in sync after a load, switch
/// or unload.
pub async fn mark_worker_model(ctx: &InferenceContext, device_id: &str, model: Option<&str>) {
    ctx.workers.set_active_model(device_id, model).await;
    ctx.scheduler
        .lock()
        .await
        .set_active_model(device_id, model.map(str::to_owned));
}

// ============================================================================
// Generation pump
// ============================================================================

/// One decoded frame of a running generation, with transport errors resolved.
///
/// HTTP surfaces (`/v1/*`) map these onto their own wire shapes; bookkeeping
/// frames the surfaces do not care about are skipped inside [`next_event`].
#[derive(Debug, Clone, PartialEq)]
pub enum PumpEvent {
    /// Prefill finished; carries the prompt token count.
    Started { prompt_tokens: u32 },
    /// A piece of generated text.
    Token(String),
    /// The generation finished cleanly.
    Finished {
        usage: bicycle_protocol::openai::Usage,
        finish: bicycle_protocol::openai::FinishReason,
    },
    /// The worker reported an error.
    Failed { code: i32, message: String },
    /// No frame arrived within the caller's timeout.
    Timeout,
    /// The worker connection closed.
    Disconnected,
}

/// Map a worker finish code onto the shared OpenAI finish reason.
pub fn finish_reason(reason: i32) -> bicycle_protocol::openai::FinishReason {
    match FinishReason::try_from(reason) {
        Ok(FinishReason::Length) => bicycle_protocol::openai::FinishReason::Length,
        _ => bicycle_protocol::openai::FinishReason::Stop,
    }
}

/// Read the next meaningful frame of a generation.
///
/// `Started`, empty and unknown frames are skipped. The deadline is `timeout`
/// from *now*: callers pass the TTFT budget on the first call and switch to
/// the per-token timeout from then on.
pub async fn next_event(generation: &mut Generation, timeout: Duration) -> PumpEvent {
    use crate::inference::metrics;

    let request_id = generation.request_id.clone();
    let request_id = request_id.as_str();
    metrics::track_poll(request_id);
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            metrics::record_done(request_id);
            return PumpEvent::Timeout;
        }
        let frame = match tokio::time::timeout(left, generation.next()).await {
            Err(_) => {
                metrics::record_done(request_id);
                return PumpEvent::Timeout;
            }
            Ok(None) => {
                metrics::record_done(request_id);
                return PumpEvent::Disconnected;
            }
            Ok(Some(frame)) => frame,
        };
        match frame.body {
            Some(worker_message::Body::GenEvent(event)) => match event.event {
                Some(gen_event::Event::Started(stats)) => {
                    metrics::record_started(request_id, stats.prompt_tokens);
                    return PumpEvent::Started {
                        prompt_tokens: stats.prompt_tokens,
                    };
                }
                Some(gen_event::Event::Token(token)) => {
                    metrics::record_token(request_id);
                    return PumpEvent::Token(token.text);
                }
                Some(gen_event::Event::Finished(stats)) => {
                    metrics::record_done(request_id);
                    return PumpEvent::Finished {
                        usage: openai::usage(stats.prompt_tokens, stats.completion_tokens),
                        finish: finish_reason(stats.finish_reason),
                    };
                }
                Some(gen_event::Event::Error(err)) => {
                    metrics::record_done(request_id);
                    return PumpEvent::Failed {
                        code: err.code,
                        message: err.message,
                    };
                }
                None => {}
            },
            Some(worker_message::Body::Error(err)) => {
                metrics::record_done(request_id);
                return PumpEvent::Failed {
                    code: err.code,
                    message: err.message,
                };
            }
            _ => {}
        }
    }
}

/// Persists the user message and the assistant reply of one turn.
///
/// Both are written at most once; the assistant text may be partial when the
/// generation was cancelled or failed.
pub struct TurnRecorder {
    sessions: Arc<SessionStore>,
    session_id: String,
    model: String,
    device_id: String,
    user_text: Option<String>,
    user_saved: bool,
    assistant_saved: bool,
    user_id: Option<i64>,
    assistant_id: Option<i64>,
    persist: bool,
    tool_trace: Option<String>,
}

impl TurnRecorder {
    pub fn new(
        sessions: Arc<SessionStore>,
        session_id: String,
        model: String,
        device_id: String,
        user_text: Option<String>,
    ) -> Self {
        Self {
            sessions,
            session_id,
            model,
            device_id,
            user_text,
            user_saved: false,
            assistant_saved: false,
            user_id: None,
            assistant_id: None,
            persist: true,
            tool_trace: None,
        }
    }

    /// Recorder for stateless turns: never writes to the session store.
    pub fn stateless(
        sessions: Arc<SessionStore>,
        session_id: String,
        model: String,
        user_text: Option<String>,
    ) -> Self {
        Self {
            persist: false,
            ..Self::new(sessions, session_id, model, String::new(), user_text)
        }
    }

    pub fn set_device(&mut self, device_id: &str) {
        self.device_id = device_id.to_owned();
    }

    /// Attach the JSON-encoded tool trace of this turn to the assistant row.
    pub fn set_tool_trace(&mut self, trace: Option<String>) {
        self.tool_trace = trace;
    }

    /// Save the user message once; returns its row id.
    pub async fn begin(&mut self) -> Option<i64> {
        if self.user_saved || !self.persist {
            return self.user_id;
        }
        self.user_saved = true;
        let user_text = self.user_text.clone()?;
        let meta = MessageMeta {
            model_id: Some(self.model.clone()),
            device_id: Some(self.device_id.clone()),
            ..MessageMeta::default()
        };
        let result = match self
            .sessions
            .ensure(&self.session_id, &self.model, &user_text)
            .await
        {
            Ok(()) => {
                self.sessions
                    .append_with(
                        &self.session_id,
                        "user",
                        &user_text,
                        MessageStatus::Complete,
                        &meta,
                    )
                    .await
            }
            Err(err) => Err(err),
        };
        match result {
            Ok(id) => self.user_id = id,
            Err(err) => tracing::warn!(%err, "failed to persist the user message"),
        }
        self.user_id
    }

    /// Persist a failed aggregation (idempotent); partial text is preserved.
    pub async fn record_aggregate_error(&mut self, err: &AggregateError) {
        let (finish_reason, error) = match err {
            AggregateError::Worker { message, .. } => ("error", message.as_str()),
            AggregateError::Timeout { .. } => ("timeout", "worker_timeout"),
            AggregateError::Disconnected { .. } => ("error", "worker_disconnected"),
        };
        self.finish(
            err.text(),
            MessageStatus::Error,
            finish_reason,
            None,
            Some(error),
        )
        .await;
    }

    /// Save the assistant reply once; returns its row id.
    pub async fn finish(
        &mut self,
        text: &str,
        status: MessageStatus,
        finish_reason: &str,
        usage: Option<Usage>,
        error: Option<&str>,
    ) -> Option<i64> {
        if !self.persist {
            return None;
        }
        self.begin().await;
        if self.assistant_saved {
            return self.assistant_id;
        }
        if text.is_empty() && error.is_none() && self.tool_trace.is_none() {
            return None;
        }
        self.assistant_saved = true;
        let meta = MessageMeta {
            model_id: Some(self.model.clone()),
            device_id: Some(self.device_id.clone()),
            prompt_tokens: usage.as_ref().map(|u| u.prompt_tokens),
            completion_tokens: usage.as_ref().map(|u| u.completion_tokens),
            finish_reason: Some(finish_reason.to_owned()),
            error: error.map(str::to_owned),
            tool_trace: self.tool_trace.clone(),
        };
        match self
            .sessions
            .append_with(&self.session_id, "assistant", text, status, &meta)
            .await
        {
            Ok(id) => self.assistant_id = id,
            Err(err) => tracing::warn!(%err, "failed to persist the assistant reply"),
        }
        self.assistant_id
    }
}

// ============================================================================
// Aggregation
// ============================================================================

/// One fully generated turn.
#[derive(Debug, Clone, PartialEq)]
pub struct Aggregated {
    pub text: String,
    pub usage: Option<Usage>,
    pub finish: OpenAiFinish,
}

/// Why aggregating a generation failed; the partial text is kept so callers
/// can persist what the client would have seen.
#[derive(Debug, thiserror::Error)]
pub enum AggregateError {
    #[error("{message}")]
    Worker {
        code: i32,
        message: String,
        text: String,
    },
    #[error("the worker did not answer in time")]
    Timeout { text: String },
    #[error("the worker connection closed")]
    Disconnected { text: String },
}

impl AggregateError {
    /// Text generated before the failure.
    pub fn text(&self) -> &str {
        match self {
            Self::Worker { text, .. } | Self::Timeout { text } | Self::Disconnected { text } => {
                text
            }
        }
    }
}

/// Read a generation to its end and apply stop sequences.
pub async fn aggregate(
    generation: &mut Generation,
    stop: Option<&Stop>,
    ttft: Duration,
    token_timeout: Duration,
) -> Result<Aggregated, AggregateError> {
    let mut text = String::new();
    let mut timeout = ttft;

    let (usage, mut finish) = loop {
        match next_event(generation, timeout).await {
            // Workers emit `Started` before prefill runs, so TTFT must still apply.
            PumpEvent::Started { .. } => {}
            PumpEvent::Token(token) => {
                timeout = token_timeout;
                text.push_str(&token);
            }
            PumpEvent::Finished { usage, finish } => break (Some(usage), finish),
            PumpEvent::Failed { code, message } => {
                return Err(AggregateError::Worker {
                    code,
                    message,
                    text,
                });
            }
            PumpEvent::Timeout => return Err(AggregateError::Timeout { text }),
            PumpEvent::Disconnected => return Err(AggregateError::Disconnected { text }),
        }
    };

    if let Some(stop) = stop
        && let Some(index) = openai::stop_find(stop, &text)
    {
        text.truncate(index);
        finish = OpenAiFinish::Stop;
    }
    Ok(Aggregated {
        text,
        usage,
        finish,
    })
}

#[cfg(test)]
mod tests {
    use super::trim_oldest;
    use super::wait_for_first_frame;
    use super::*;
    use crate::{
        control::nodes::worker_link::Generation,
        conversations::store::{MessageStatus, SessionStore},
    };
    use bicycle_protocol::v1::GenEvent;
    use bicycle_protocol::v1::GenStarted;
    use bicycle_protocol::v1::Token;
    use bicycle_protocol::v1::WorkerMessage;
    use bicycle_protocol::v1::{ChatMessage, ErrorCode, RequestError, gen_event, worker_message};
    use std::sync::Arc;

    fn started() -> WorkerMessage {
        WorkerMessage::event(
            "r",
            1,
            worker_message::Body::GenEvent(GenEvent {
                event: Some(gen_event::Event::Started(GenStarted {
                    model_id: "m".into(),
                    prompt_tokens: 2,
                    kv_reused: false,
                })),
            }),
        )
    }

    #[test]
    fn resolve_sampling_prefers_overrides_then_device_then_router() {
        let fallback = SamplingParams {
            temperature: 0.7,
            top_p: 0.95,
            top_k: 40,
            repeat_penalty: 1.1,
            seed: 0,
            max_tokens: 4096,
        };
        let device = SamplingParams {
            temperature: 0.6,
            top_p: 0.9,
            top_k: 20,
            repeat_penalty: 1.2,
            seed: 7,
            max_tokens: 2048,
        };

        // All fields left empty: device defaults win over router defaults.
        let from_device = resolve_sampling(&SamplingOverrides::default(), Some(&device), &fallback);
        assert_eq!(from_device, device);

        // Without device-reported defaults, fall back to router defaults.
        let from_router = resolve_sampling(&SamplingOverrides::default(), None, &fallback);
        assert_eq!(from_router, fallback);

        // Explicit composer fields win over both; unset ones still come from the device.
        let overrides = SamplingOverrides {
            temperature: Some(1.2),
            max_tokens: Some(512),
            seed: Some(0),
            ..SamplingOverrides::default()
        };
        let merged = resolve_sampling(&overrides, Some(&device), &fallback);
        assert_eq!(
            merged,
            SamplingParams {
                temperature: 1.2,
                max_tokens: 512,
                seed: 0,
                ..device
            }
        );
    }

    fn token() -> WorkerMessage {
        WorkerMessage::event(
            "r",
            2,
            worker_message::Body::GenEvent(GenEvent {
                event: Some(gen_event::Event::Token(Token {
                    token_id: 1,
                    text: "hi".into(),
                })),
            }),
        )
    }

    fn error(retryable: bool) -> WorkerMessage {
        WorkerMessage::event(
            "r",
            2,
            worker_message::Body::GenEvent(GenEvent {
                event: Some(gen_event::Event::Error(RequestError {
                    code: ErrorCode::Internal as i32,
                    message: "boom".into(),
                    retryable,
                })),
            }),
        )
    }

    fn overflow() -> WorkerMessage {
        WorkerMessage::event(
            "r",
            2,
            worker_message::Body::GenEvent(GenEvent {
                event: Some(gen_event::Event::Error(RequestError {
                    code: ErrorCode::ContextOverflow as i32,
                    message: "context overflow".into(),
                    retryable: false,
                })),
            }),
        )
    }

    #[tokio::test]
    async fn context_overflow_is_reported_for_trimming() {
        let mut generation = Generation::test(vec![started(), overflow()]);
        match wait_for_first_frame(&mut generation, 1).await {
            Err(ChatError::Worker { code, .. }) => {
                assert_eq!(code, ErrorCode::ContextOverflow as i32);
            }
            other => panic!("expected a context overflow, got {other:?}"),
        }
    }

    #[test]
    fn trimming_keeps_system_and_the_latest_message() {
        let mut messages: Vec<ChatMessage> = [
            ("system", "sys"),
            ("user", "u1"),
            ("assistant", "a1"),
            ("user", "u2"),
            ("assistant", "a2"),
            ("user", "u3"),
        ]
        .into_iter()
        .map(|(role, content)| ChatMessage {
            role: role.into(),
            content: content.into(),
        })
        .collect();

        assert!(trim_oldest(&mut messages));
        assert_eq!(messages[0].content, "sys");
        assert_eq!(messages.last().unwrap().content, "u3");

        while trim_oldest(&mut messages) {}
        assert_eq!(messages.len(), 2, "system + newest");
        assert_eq!(messages[1].content, "u3");
    }

    #[test]
    fn history_budget_keeps_output_and_a_floor() {
        let budget = history_budget(8192, 1024);
        assert!(budget < 8192 - 1024);
        assert!(budget > 6000);
        assert_eq!(history_budget(100, 4096), 256);
    }

    #[test]
    fn fitting_messages_keeps_system_and_the_newest_turns() {
        let messages: Vec<ChatMessage> = [
            ("system", "规则".repeat(100)),
            ("user", "旧问题".repeat(500)),
            ("assistant", "旧回答".repeat(500)),
            ("user", "新问题".to_owned()),
        ]
        .into_iter()
        .map(|(role, content)| ChatMessage {
            role: role.into(),
            content,
        })
        .collect();

        let fitted = fit_messages(messages, 120);
        assert_eq!(fitted[0].role, "system");
        assert!(fitted[0].content.chars().count() < 300);
        assert_eq!(fitted.last().unwrap().content, "新问题");
        let used: usize = fitted
            .iter()
            .map(|message| bicycle_llm::context::estimate_tokens(&message.content) + 4)
            .sum();
        assert!(used <= 140, "fitted prompt used {used} tokens");
    }

    #[tokio::test]
    async fn retryable_error_before_first_token_is_reported() {
        let mut generation = Generation::test(vec![started(), error(true)]);
        let err = wait_for_first_frame(&mut generation, 1).await.unwrap_err();
        assert!(matches!(err, ChatError::Worker { .. }));
    }

    #[tokio::test]
    async fn fatal_error_is_passed_to_the_caller() {
        let mut generation = Generation::test(vec![error(false)]);
        wait_for_first_frame(&mut generation, 1).await.unwrap();
        assert!(matches!(
            generation.next().await.unwrap().body,
            Some(worker_message::Body::GenEvent(_))
        ));
    }

    #[tokio::test]
    async fn peeked_frames_are_put_back() {
        let mut generation = Generation::test(vec![started(), token()]);
        wait_for_first_frame(&mut generation, 1).await.unwrap();
        for _ in 0..2 {
            assert!(matches!(
                generation.next().await.unwrap().body,
                Some(worker_message::Body::GenEvent(_))
            ));
        }
        assert!(generation.next().await.is_none());
    }

    #[tokio::test]
    async fn recorder_persists_a_partial_reply_once() {
        let sessions = Arc::new(SessionStore::open_in_memory().await.unwrap());
        let mut recorder = TurnRecorder::new(
            sessions.clone(),
            "s1".into(),
            "m".into(),
            "phone-1".into(),
            Some("hi".into()),
        );
        assert!(recorder.begin().await.is_some());
        let id = recorder
            .finish("Hel", MessageStatus::Partial, "cancelled", None, None)
            .await;
        assert!(id.is_some());

        let messages = sessions.messages("s1").await.unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].status, MessageStatus::Partial);
        assert_eq!(messages[1].device_id.as_deref(), Some("phone-1"));

        // A later terminal event for the same turn is ignored.
        recorder
            .finish("Hello", MessageStatus::Complete, "stop", None, None)
            .await;
        assert_eq!(sessions.messages("s1").await.unwrap().len(), 2);
    }
}
