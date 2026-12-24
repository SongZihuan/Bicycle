//! Runner actor: owns the engine, serializes lifecycle and generation work.
//!
//! The actor runs on a dedicated OS thread because engines block. Commands
//! arrive over a bounded channel; the session never blocks on it (a full
//! queue is reported as `queue_full`). Cancellation bypasses the queue: a
//! shared abort flag is flipped directly by `Stop`.

use std::{
    collections::HashMap,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use bicycle_protocol::{
    config::LoadConfig,
    session::Seq,
    v1::{
        BusyPolicy, EmbedRequest, EmbedResponse, Embedding, ErrorCode, GenEvent, GenFinished,
        GenStarted, GenerateRequest, InferenceParams, ModelState, RequestError, RuntimeState,
        SwitchEvent, SwitchPhase, SwitchRequest, Token, WorkerMessage, gen_event, worker_message,
    },
};
use tokio::sync::mpsc;

use crate::{
    engine::{EmbedInput, Engine, EngineToken, GenStart, GenerateInput},
    lifecycle::{Lifecycle, LifecycleEvent, transition},
    switch::{SwitchMachine, busy_policy},
};

/// How long a token may wait for a consumer before the generation is aborted.
pub const STALL_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a terminal frame may wait for a consumer. Short: the runner must
/// not stay busy on a client that stopped reading.
pub const TERMINAL_SEND_TIMEOUT: Duration = Duration::from_secs(1);

/// How long a switch waits for in-flight work before force-cancelling it
/// (`BusyPolicy::Drain`).
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(300);

/// Snapshot of the runner, used to fill `DeviceStatus`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunnerStatus {
    pub active_model: Option<String>,
    pub lifecycle: Lifecycle,
    /// Last switch phase reported while a switch is running.
    pub switch_phase: Option<SwitchPhase>,
    /// Decode speed of the last finished generation, tokens/second.
    pub tokens_per_sec: f32,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DispatchError {
    #[error("the worker queue is full")]
    QueueFull,
    #[error("the runner has stopped")]
    Stopped,
}

impl DispatchError {
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::QueueFull => ErrorCode::QueueFull,
            Self::Stopped => ErrorCode::Internal,
        }
    }

    pub fn retryable(&self) -> bool {
        matches!(self, Self::QueueFull)
    }
}

enum RunnerCommand {
    Load {
        request_id: String,
        model_id: String,
        options: LoadConfig,
        events: mpsc::Sender<WorkerMessage>,
    },
    Unload {
        request_id: String,
        events: mpsc::Sender<WorkerMessage>,
    },
    Generate {
        request_id: String,
        request: GenerateRequest,
        events: mpsc::Sender<WorkerMessage>,
        abort: Arc<AtomicBool>,
    },
    Embed {
        request_id: String,
        request: EmbedRequest,
        events: mpsc::Sender<WorkerMessage>,
    },
    Switch {
        request_id: String,
        request: SwitchRequest,
        events: mpsc::Sender<WorkerMessage>,
        completion: Arc<SwitchCompletion>,
    },
    /// Model state changed outside the runner command queue (e.g. Android
    /// preloading or switching through `LlmBridge`). Syncs cached engine
    /// state so later loads/switches from the router do not trust stale data.
    Observe { active_model: Option<String> },
}

/// Lets the drain watchdog learn that the switch it guards has finished.
#[derive(Debug, Default)]
struct SwitchCompletion {
    done: Mutex<bool>,
    finished: Condvar,
}

impl SwitchCompletion {
    fn finish(&self) {
        *self.done.lock().expect("switch completion poisoned") = true;
        self.finished.notify_all();
    }

    /// Wait up to `timeout`; returns whether the switch already finished.
    fn wait_timeout(&self, timeout: Duration) -> bool {
        let done = self.done.lock().expect("switch completion poisoned");
        let (done, _) = self
            .finished
            .wait_timeout_while(done, timeout, |done| !*done)
            .expect("switch completion poisoned");
        *done
    }
}

/// Publishes runner snapshots and wakes the session when they change.
///
/// The session turns each wake-up into one `DeviceStatus` frame, so the
/// router learns about load/unload/switch transitions (and fresh decode
/// speed) without polling.
#[derive(Clone)]
struct StatusSink {
    status: Arc<Mutex<RunnerStatus>>,
    engine_params: Arc<Mutex<Option<InferenceParams>>>,
    events: Arc<Mutex<Option<mpsc::Sender<bool>>>>,
}

impl StatusSink {
    /// Replace the snapshot and notify when it actually changed.
    /// `urgent` frames bypass the session's telemetry throttle.
    fn publish(
        &self,
        lifecycle: Lifecycle,
        switch_phase: Option<SwitchPhase>,
        engine: &dyn Engine,
        urgent: bool,
    ) {
        // Only a model that finished loading (or a restored Ready model) has
        // valid launch parameters to report.
        let next_params = if lifecycle == Lifecycle::Ready {
            engine.resolved_params()
        } else {
            None
        };
        // Short, non-nested lock scopes: `observe_engine` acquires the same two
        // locks in the opposite order, so nesting them here could deadlock.
        let params_changed = {
            let mut guard = self.engine_params.lock().expect("engine params poisoned");
            let changed = *guard != next_params;
            *guard = next_params;
            changed
        };
        let status_changed = {
            let mut status = self.status.lock().expect("status poisoned");
            let next = RunnerStatus {
                active_model: engine.active_model().map(str::to_owned),
                lifecycle,
                switch_phase,
                tokens_per_sec: status.tokens_per_sec,
            };
            if *status == next {
                false
            } else {
                *status = next;
                true
            }
        };
        if status_changed || params_changed {
            self.notify(urgent);
        }
    }

    /// Record the model the engine actually holds (generation may unload it).
    fn record_active_model(&self, engine: &dyn Engine) {
        let model = engine.active_model().map(str::to_owned);
        let next_params = if model.is_some() {
            engine.resolved_params()
        } else {
            None
        };
        let params_changed = {
            let mut guard = self.engine_params.lock().expect("engine params poisoned");
            let changed = *guard != next_params;
            *guard = next_params;
            changed
        };
        let status_changed = {
            let mut status = self.status.lock().expect("status poisoned");
            if status.active_model == model {
                false
            } else {
                status.active_model = model;
                true
            }
        };
        if status_changed || params_changed {
            self.notify(false);
        }
    }

    /// Record the decode speed of a finished generation.
    fn record_tokens_per_sec(&self, tokens_per_sec: f32) {
        let mut status = self.status.lock().expect("status poisoned");
        if (status.tokens_per_sec - tokens_per_sec).abs() < 0.5 {
            return;
        }
        status.tokens_per_sec = tokens_per_sec;
        drop(status);
        self.notify(false);
    }

    fn notify(&self, urgent: bool) {
        if let Some(events) = self.events.lock().expect("status events poisoned").as_ref() {
            // A full queue already has a wake-up pending: the session always
            // pushes the latest snapshot, so dropping this one is safe.
            let _ = events.try_send(urgent);
        }
    }
}

/// State shared by every [`RunnerHandle`] clone.
///
/// Handles are cloned freely (status snapshots, sync tasks, the Android
/// service ticker), so cancellation on drop belongs here: it runs exactly
/// once, when the *last* handle goes away, instead of on every clone drop.
#[derive(Debug)]
struct RunnerShared {
    tx: mpsc::Sender<RunnerCommand>,
    aborts: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    status: Arc<Mutex<RunnerStatus>>,
    engine_params: Arc<Mutex<Option<InferenceParams>>>,
    switching: Arc<AtomicUsize>,
    status_events: Arc<Mutex<Option<mpsc::Sender<bool>>>>,
}

impl Drop for RunnerShared {
    fn drop(&mut self) {
        // The session is going away: cancel in-flight work so the runner
        // thread exits promptly instead of finishing a long generation.
        for abort in self.aborts.lock().expect("aborts poisoned").values() {
            abort.store(true, Ordering::SeqCst);
        }
    }
}

/// Handle used by the session to drive the runner.
#[derive(Debug, Clone)]
pub struct RunnerHandle {
    shared: Arc<RunnerShared>,
    supports_embed: bool,
}

impl RunnerHandle {
    /// Start the runner thread. `capacity` bounds queued commands.
    pub fn spawn(engine: Box<dyn Engine>, capacity: usize) -> Self {
        let (tx, rx) = mpsc::channel(capacity);
        let aborts = Arc::new(Mutex::new(HashMap::new()));
        let status = Arc::new(Mutex::new(RunnerStatus::default()));
        let engine_params = Arc::new(Mutex::new(None));
        let switching = Arc::new(AtomicUsize::new(0));
        let status_events = Arc::new(Mutex::new(None));
        let supports_embed = engine.supports_embed();

        let thread_aborts = aborts.clone();
        let thread_switching = switching.clone();
        let sink = StatusSink {
            status: status.clone(),
            engine_params: engine_params.clone(),
            events: status_events.clone(),
        };
        std::thread::Builder::new()
            .name("bicycle-runner".into())
            .spawn(move || {
                runner_loop(engine, rx, thread_aborts, sink, thread_switching);
            })
            .expect("spawn runner thread");

        Self {
            shared: Arc::new(RunnerShared {
                tx,
                aborts,
                status,
                engine_params,
                switching,
                status_events,
            }),
            supports_embed,
        }
    }

    /// Wake the session whenever the runner snapshot changes. `true` marks
    /// lifecycle transitions, which skip the telemetry throttle.
    pub fn set_status_notifier(&self, events: mpsc::Sender<bool>) {
        *self
            .shared
            .status_events
            .lock()
            .expect("status events poisoned") = Some(events);
    }

    /// Commands queued behind the one the runner is executing.
    pub fn queue_depth(&self) -> u32 {
        (self.shared.tx.max_capacity() - self.shared.tx.capacity()) as u32
    }

    /// Whether the engine behind this runner can serve embedding requests.
    pub fn supports_embed(&self) -> bool {
        self.supports_embed
    }

    pub fn status(&self) -> RunnerStatus {
        self.shared.status.lock().expect("status poisoned").clone()
    }

    /// Resolved inference parameters of the resident model, when known.
    pub fn engine_params(&self) -> Option<InferenceParams> {
        self.shared
            .engine_params
            .lock()
            .expect("engine params poisoned")
            .clone()
    }

    /// Adopt model state produced outside the runner (Android startup
    /// preload, manual model switch on the phone, `:llm` recovery), update the
    /// status snapshot used by `DeviceStatus`, and wake the session so it
    /// reports the change to the router immediately.
    pub fn observe_engine(&self, active_model: Option<String>, params: Option<InferenceParams>) {
        let lifecycle = if active_model.is_some() {
            Lifecycle::Ready
        } else {
            Lifecycle::Unloaded
        };
        let (model_changed, changed) = {
            let mut engine_params = self
                .shared
                .engine_params
                .lock()
                .expect("engine params poisoned");
            let mut status = self.shared.status.lock().expect("status poisoned");
            let model_changed = status.active_model != active_model
                || status.lifecycle != lifecycle
                || status.switch_phase.is_some();
            if model_changed {
                status.active_model = active_model.clone();
                status.lifecycle = lifecycle;
                status.switch_phase = None;
            }
            let mut params_changed = false;
            if active_model.is_none() {
                params_changed = engine_params.is_some();
                *engine_params = None;
            } else if params.is_some() && *engine_params != params {
                *engine_params = params;
                params_changed = true;
            }
            (model_changed, model_changed || params_changed)
        };
        // Keep the runner thread's cached engine model and local lifecycle in
        // sync so a later router load/switch cannot skip a needed load.
        if model_changed {
            let _ = self
                .shared
                .tx
                .try_send(RunnerCommand::Observe { active_model });
        }
        if changed
            && let Some(events) = self
                .shared
                .status_events
                .lock()
                .expect("status events poisoned")
                .as_ref()
        {
            let _ = events.try_send(true);
        }
    }

    /// Whether a switch is queued or running. New generations are rejected
    /// while this is true.
    pub fn is_switching(&self) -> bool {
        self.shared.switching.load(Ordering::SeqCst) > 0
    }

    /// Flip the abort flag of a running request (idempotent, unknown ids are
    /// a no-op).
    pub fn stop(&self, target_request_id: &str) {
        if let Some(flag) = self
            .shared
            .aborts
            .lock()
            .expect("aborts poisoned")
            .get(target_request_id)
        {
            flag.store(true, Ordering::SeqCst);
        }
    }

    pub async fn load(
        &self,
        request_id: String,
        model_id: String,
        n_ctx: u32,
        events: mpsc::Sender<WorkerMessage>,
    ) -> Result<(), DispatchError> {
        self.load_with_options(
            request_id,
            model_id,
            LoadConfig {
                n_ctx,
                ..LoadConfig::default()
            },
            events,
        )
        .await
    }

    /// Load with the full option set sent by the router.
    pub async fn load_with_options(
        &self,
        request_id: String,
        model_id: String,
        options: LoadConfig,
        events: mpsc::Sender<WorkerMessage>,
    ) -> Result<(), DispatchError> {
        self.shared
            .tx
            .try_send(RunnerCommand::Load {
                request_id,
                model_id,
                options,
                events,
            })
            .map_err(map_send_error)
    }

    pub async fn unload(
        &self,
        request_id: String,
        events: mpsc::Sender<WorkerMessage>,
    ) -> Result<(), DispatchError> {
        self.shared
            .tx
            .try_send(RunnerCommand::Unload { request_id, events })
            .map_err(map_send_error)
    }

    pub async fn generate(
        &self,
        request_id: String,
        request: GenerateRequest,
        events: mpsc::Sender<WorkerMessage>,
    ) -> Result<(), DispatchError> {
        // Register the abort flag before the command is queued so `Stop`,
        // `Cancel` switches and the drain watchdog can cancel it even if the
        // runner has not picked it up yet.
        let abort = Arc::new(AtomicBool::new(false));
        self.shared
            .aborts
            .lock()
            .expect("aborts poisoned")
            .insert(request_id.clone(), abort.clone());
        match self.shared.tx.try_send(RunnerCommand::Generate {
            request_id: request_id.clone(),
            request,
            events,
            abort,
        }) {
            Ok(()) => Ok(()),
            Err(err) => {
                self.shared
                    .aborts
                    .lock()
                    .expect("aborts poisoned")
                    .remove(&request_id);
                Err(map_send_error(err))
            }
        }
    }

    /// Queue an embedding batch. The reply is a single `EmbedResponse` (or an
    /// `Error`) on `events`; unlike generation there is no token stream and no
    /// abort handle.
    pub async fn embed(
        &self,
        request_id: String,
        request: EmbedRequest,
        events: mpsc::Sender<WorkerMessage>,
    ) -> Result<(), DispatchError> {
        match self.shared.tx.try_send(RunnerCommand::Embed {
            request_id,
            request,
            events,
        }) {
            Ok(()) => Ok(()),
            Err(err) => Err(map_send_error(err)),
        }
    }

    /// Queue a device-level switch (drain deadline [`DRAIN_TIMEOUT`]).
    pub async fn switch(
        &self,
        request_id: String,
        request: SwitchRequest,
        events: mpsc::Sender<WorkerMessage>,
    ) -> Result<(), DispatchError> {
        self.switch_with_timeout(request_id, request, events, DRAIN_TIMEOUT)
            .await
    }

    /// Queue a switch with an explicit drain deadline (tests use a short one).
    pub async fn switch_with_timeout(
        &self,
        request_id: String,
        request: SwitchRequest,
        events: mpsc::Sender<WorkerMessage>,
        drain_timeout: Duration,
    ) -> Result<(), DispatchError> {
        let policy = busy_policy(request.on_busy);
        let completion = Arc::new(SwitchCompletion::default());

        // Mark the runner as switching before enqueueing so the session
        // rejects new generations from this point on.
        self.shared.switching.fetch_add(1, Ordering::SeqCst);
        let command = RunnerCommand::Switch {
            request_id,
            request,
            events,
            completion: completion.clone(),
        };
        if let Err(err) = self.shared.tx.try_send(command) {
            self.shared.switching.fetch_sub(1, Ordering::SeqCst);
            completion.finish();
            return Err(map_send_error(err));
        }

        match policy {
            // Abort whatever is running; the switch runs next.
            BusyPolicy::Cancel => self.abort_all(),
            // Wait for running work, but give up after the deadline.
            BusyPolicy::Drain => {
                spawn_drain_watchdog(self.shared.aborts.clone(), completion, drain_timeout);
            }
            // Wait for running work indefinitely.
            _ => {}
        }
        Ok(())
    }

    /// Flip the abort flag of every running generation.
    fn abort_all(&self) {
        for abort in self.shared.aborts.lock().expect("aborts poisoned").values() {
            abort.store(true, Ordering::SeqCst);
        }
    }
}

/// Force-cancel in-flight work when a draining switch exceeds its deadline.
fn spawn_drain_watchdog(
    aborts: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    completion: Arc<SwitchCompletion>,
    timeout: Duration,
) {
    std::thread::Builder::new()
        .name("bicycle-drain".into())
        .spawn(move || {
            if completion.wait_timeout(timeout) {
                return;
            }
            tracing::warn!(
                ?timeout,
                "switch drain timed out; cancelling in-flight work"
            );
            for abort in aborts.lock().expect("aborts poisoned").values() {
                abort.store(true, Ordering::SeqCst);
            }
        })
        .expect("spawn drain watchdog");
}

fn map_send_error(err: mpsc::error::TrySendError<RunnerCommand>) -> DispatchError {
    match err {
        mpsc::error::TrySendError::Full(_) => DispatchError::QueueFull,
        mpsc::error::TrySendError::Closed(_) => DispatchError::Stopped,
    }
}

fn runner_loop(
    mut engine: Box<dyn Engine>,
    mut rx: mpsc::Receiver<RunnerCommand>,
    aborts: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    sink: StatusSink,
    switching: Arc<AtomicUsize>,
) {
    let mut lifecycle = Lifecycle::Unloaded;
    let mut active_load = LoadConfig::default();

    while let Some(command) = rx.blocking_recv() {
        match command {
            RunnerCommand::Load {
                request_id,
                model_id,
                options,
                events,
            } => {
                let mut seq = Seq::default();
                let mut state = |model_id: &str, state: RuntimeState, error: &str| {
                    WorkerMessage::event(
                        &request_id,
                        seq.next_seq(),
                        worker_message::Body::ModelState(ModelState {
                            model_id: model_id.to_owned(),
                            state: state as i32,
                            error: error.to_owned(),
                        }),
                    )
                };

                if lifecycle == Lifecycle::Ready && engine.active_model() == Some(model_id.as_str())
                {
                    let _ = events.blocking_send(state(&model_id, RuntimeState::Ready, ""));
                    continue;
                }
                if lifecycle == Lifecycle::Failed {
                    lifecycle = transition(lifecycle, LifecycleEvent::Reset).unwrap_or(lifecycle);
                }
                let Ok(next) = transition(lifecycle, LifecycleEvent::LoadRequested) else {
                    let _ = events.blocking_send(state(
                        &model_id,
                        RuntimeState::Failed,
                        "a model is already loaded or switching",
                    ));
                    continue;
                };
                lifecycle = next;
                sink.publish(lifecycle, None, &*engine, true);
                let _ = events.blocking_send(state(&model_id, RuntimeState::Loading, ""));

                match engine.load(&model_id, &options) {
                    Ok(()) => {
                        active_load = options;
                        lifecycle = transition(lifecycle, LifecycleEvent::LoadSucceeded)
                            .unwrap_or(lifecycle);
                        sink.publish(lifecycle, None, &*engine, true);
                        let _ = events.blocking_send(state(&model_id, RuntimeState::Ready, ""));
                    }
                    Err(err) => {
                        lifecycle =
                            transition(lifecycle, LifecycleEvent::Failed).unwrap_or(lifecycle);
                        sink.publish(lifecycle, None, &*engine, true);
                        let _ = events.blocking_send(state(
                            &model_id,
                            RuntimeState::Failed,
                            &err.to_string(),
                        ));
                    }
                }
            }

            RunnerCommand::Unload { request_id, events } => {
                let mut seq = Seq::default();
                let model_id = engine.active_model().unwrap_or_default().to_owned();
                if lifecycle == Lifecycle::Ready
                    && let Ok(next) = transition(lifecycle, LifecycleEvent::UnloadRequested)
                {
                    lifecycle = next;
                    sink.publish(lifecycle, None, &*engine, true);
                    let _ = events.blocking_send(WorkerMessage::event(
                        &request_id,
                        seq.next_seq(),
                        worker_message::Body::ModelState(ModelState {
                            model_id: model_id.clone(),
                            state: RuntimeState::Unloading as i32,
                            error: String::new(),
                        }),
                    ));
                }
                // A failed load may still hold engine resources even though the
                // lifecycle says Failed: unload unconditionally, then report.
                engine.unload();
                active_load = LoadConfig::default();
                lifecycle = transition(lifecycle, LifecycleEvent::UnloadSucceeded)
                    .unwrap_or(Lifecycle::Unloaded);
                sink.publish(lifecycle, None, &*engine, true);
                let _ = events.blocking_send(WorkerMessage::event(
                    &request_id,
                    seq.next_seq(),
                    worker_message::Body::ModelState(ModelState {
                        model_id,
                        state: RuntimeState::Unloaded as i32,
                        error: String::new(),
                    }),
                ));
            }

            RunnerCommand::Generate {
                request_id,
                request,
                events,
                abort,
            } => {
                if switching.load(Ordering::SeqCst) > 0 {
                    aborts.lock().expect("aborts poisoned").remove(&request_id);
                    let _ = events.blocking_send(WorkerMessage::event(
                        &request_id,
                        1,
                        worker_message::Body::Error(RequestError {
                            code: ErrorCode::ModelSwitching as i32,
                            message: "a model switch is in progress".into(),
                            retryable: true,
                        }),
                    ));
                    continue;
                }
                generate(
                    &mut *engine,
                    &request_id,
                    request,
                    &events,
                    &abort,
                    &aborts,
                    &sink,
                );
            }

            RunnerCommand::Embed {
                request_id,
                request,
                events,
            } => {
                if switching.load(Ordering::SeqCst) > 0 {
                    let _ = events.blocking_send(WorkerMessage::event(
                        &request_id,
                        1,
                        worker_message::Body::Error(RequestError {
                            code: ErrorCode::ModelSwitching as i32,
                            message: "a model switch is in progress".into(),
                            retryable: true,
                        }),
                    ));
                    continue;
                }
                embed(&mut *engine, &request_id, request, &events);
            }

            RunnerCommand::Switch {
                request_id,
                request,
                events,
                completion,
            } => {
                switch_model(
                    &mut *engine,
                    &mut lifecycle,
                    &mut active_load,
                    &request_id,
                    request,
                    &events,
                    &aborts,
                    &sink,
                    &completion,
                );
                sink.publish(lifecycle, None, &*engine, true);
                completion.finish();
                switching.fetch_sub(1, Ordering::SeqCst);
            }

            RunnerCommand::Observe { active_model } => {
                let next_lifecycle = if active_model.is_some() {
                    Lifecycle::Ready
                } else {
                    Lifecycle::Unloaded
                };
                engine.sync_external_model(active_model);
                lifecycle = next_lifecycle;
            }
        }
    }
}

/// Embed a batch of inputs and reply with a single `EmbedResponse` frame
/// (or a terminal `Error`). No abort handle: embedding is one-shot and
/// expected to be fast, so the only cancellation point is a switch, which is
/// rejected before the engine is touched.
fn embed(
    engine: &mut dyn Engine,
    request_id: &str,
    request: EmbedRequest,
    events: &mpsc::Sender<WorkerMessage>,
) {
    let input = EmbedInput {
        model_id: &request.model_id,
        inputs: &request.inputs,
    };

    match engine.embed(input, &AtomicBool::new(false)) {
        Ok(stats) => {
            let frame = WorkerMessage::event(
                request_id,
                1,
                worker_message::Body::EmbedResponse(EmbedResponse {
                    embeddings: stats
                        .embeddings
                        .into_iter()
                        .enumerate()
                        .map(|(index, vector)| Embedding {
                            index: index as u32,
                            vector,
                        })
                        .collect(),
                    prompt_tokens: stats.prompt_tokens,
                }),
            );
            let _ = events.blocking_send(frame);
        }
        Err(err) => {
            let frame = WorkerMessage::event(
                request_id,
                1,
                worker_message::Body::Error(RequestError {
                    code: err.code() as i32,
                    message: err.to_string(),
                    retryable: err.retryable(),
                }),
            );
            let _ = events.blocking_send(frame);
        }
    }
}

fn generate(
    engine: &mut dyn Engine,
    request_id: &str,
    request: GenerateRequest,
    events: &mpsc::Sender<WorkerMessage>,
    abort: &AtomicBool,
    aborts: &Mutex<HashMap<String, Arc<AtomicBool>>>,
    sink: &StatusSink,
) {
    // Shares one sequence counter between the start and token callbacks.
    let seq = std::cell::Cell::new(0u64);
    let next = || {
        let value = seq.get() + 1;
        seq.set(value);
        value
    };

    // Cancelled while queued: report the terminal error without touching the
    // engine (it may hold a different model).
    if abort.load(Ordering::SeqCst) {
        let _ = events.blocking_send(WorkerMessage::event(
            request_id,
            next(),
            worker_message::Body::GenEvent(GenEvent {
                event: Some(gen_event::Event::Error(RequestError {
                    code: ErrorCode::Cancelled as i32,
                    message: "generation cancelled".into(),
                    retryable: false,
                })),
            }),
        ));
        aborts.lock().expect("aborts poisoned").remove(request_id);
        return;
    }

    let sampling = request.sampling.unwrap_or_default();
    let grammar = (!request.grammar_gbnf.is_empty()).then_some(request.grammar_gbnf.as_str());
    let chat_template = (!request.chat_template_override.is_empty())
        .then_some(request.chat_template_override.as_str());
    let input = GenerateInput {
        model_id: &request.model_id,
        session_id: &request.session_id,
        messages: &request.messages,
        sampling: &sampling,
        grammar,
        chat_template,
    };

    let mut stalled = false;
    let result = engine.generate(
        input,
        abort,
        &mut |start: GenStart| {
            let frame = WorkerMessage::event(
                request_id,
                next(),
                worker_message::Body::GenEvent(GenEvent {
                    event: Some(gen_event::Event::Started(GenStarted {
                        model_id: request.model_id.clone(),
                        prompt_tokens: start.prompt_tokens,
                        kv_reused: start.kv_reused(),
                    })),
                }),
            );
            let _ = send_bounded(events, frame, abort);
        },
        &mut |token: EngineToken| {
            let frame = WorkerMessage::event(
                request_id,
                next(),
                worker_message::Body::GenEvent(GenEvent {
                    event: Some(gen_event::Event::Token(Token {
                        token_id: token.token_id,
                        text: token.text,
                    })),
                }),
            );
            if send_bounded(events, frame, abort).is_err() {
                stalled = true;
                abort.store(true, Ordering::SeqCst);
                false
            } else {
                true
            }
        },
    );

    aborts.lock().expect("aborts poisoned").remove(request_id);
    sink.record_active_model(engine);

    match result {
        Ok(stats) => {
            let tokens_per_sec = if stats.decode_ms > 0.0 {
                stats.completion_tokens as f32 * 1000.0 / stats.decode_ms as f32
            } else {
                0.0
            };
            sink.record_tokens_per_sec(tokens_per_sec);
            let frame = WorkerMessage::event(
                request_id,
                next(),
                worker_message::Body::GenEvent(GenEvent {
                    event: Some(gen_event::Event::Finished(GenFinished {
                        prompt_tokens: stats.prompt_tokens,
                        completion_tokens: stats.completion_tokens,
                        ttft_ms: stats.ttft_ms,
                        decode_ms: stats.decode_ms,
                        finish_reason: stats.finish_reason as i32,
                    })),
                }),
            );
            let _ = send_terminal(events, frame);
        }
        Err(err) => {
            let message = if stalled {
                "consumer stalled".to_owned()
            } else {
                err.to_string()
            };
            let code = if stalled {
                ErrorCode::Internal
            } else {
                err.code()
            };
            let frame = WorkerMessage::event(
                request_id,
                next(),
                worker_message::Body::GenEvent(GenEvent {
                    event: Some(gen_event::Event::Error(RequestError {
                        code: code as i32,
                        message,
                        retryable: !stalled && err.retryable(),
                    })),
                }),
            );
            let _ = send_terminal(events, frame);
        }
    }
}

/// Run one device-level switch: drain, unload, load, warm up, ready.
///
/// Every failure rolls the previous model back (if it had been unloaded) and
/// ends with a terminal `FAILED` event carrying the reason.
#[allow(clippy::too_many_arguments)]
fn switch_model(
    engine: &mut dyn Engine,
    lifecycle: &mut Lifecycle,
    active_load: &mut LoadConfig,
    request_id: &str,
    request: SwitchRequest,
    events: &mpsc::Sender<WorkerMessage>,
    aborts: &Mutex<HashMap<String, Arc<AtomicBool>>>,
    sink: &StatusSink,
    completion: &SwitchCompletion,
) {
    let mut seq = Seq::default();
    let target = request.model_id;
    let requested_ctx = request.n_ctx;
    // Reload a resident model when the router explicitly asks for a different
    // context size than it was loaded with (e.g. a small preload context).
    let context_matches = requested_ctx == 0 || requested_ctx == active_load.n_ctx;

    // A previous failed load may have left the engine in an unknown state.
    if *lifecycle == Lifecycle::Failed {
        engine.unload();
        *lifecycle = Lifecycle::Unloaded;
        *active_load = LoadConfig::default();
    }

    let previous = engine.active_model().map(str::to_owned);
    let previous_load = active_load.clone();
    // Keep the current context only when the router did not ask for one:
    // inheriting a small context for a bigger model can OOM the phone.
    let mut switch_load = previous_load.clone();
    if requested_ctx > 0 {
        switch_load.n_ctx = requested_ctx;
    }

    // Switching to the serving model is a no-op, but still terminal for the
    // request's event stream.
    if *lifecycle == Lifecycle::Ready
        && previous.as_deref() == Some(target.as_str())
        && context_matches
    {
        send_switch(
            events,
            &mut seq,
            request_id,
            &target,
            SwitchPhase::Ready,
            "",
        );
        return;
    }

    let abort = Arc::new(AtomicBool::new(false));
    aborts
        .lock()
        .expect("aborts poisoned")
        .insert(request_id.to_owned(), abort.clone());

    let mut machine = SwitchMachine::begin(target.clone(), previous.clone());
    phase_event(
        events,
        &mut seq,
        &mut machine,
        request_id,
        SwitchPhase::Draining,
        "",
    );
    sink.publish(*lifecycle, Some(machine.phase()), engine, true);
    // Draining is over: the watchdog must not cancel the switch itself.
    completion.finish();

    if abort.load(Ordering::SeqCst) {
        finish_switch(
            events,
            &mut seq,
            &mut machine,
            request_id,
            "switch cancelled",
            aborts,
        );
        return;
    }

    // Unload the model being replaced.
    let mut unloaded = false;
    if previous.is_some() || *lifecycle != Lifecycle::Unloaded {
        phase_event(
            events,
            &mut seq,
            &mut machine,
            request_id,
            SwitchPhase::Unloading,
            "",
        );
        if let Ok(next) = transition(*lifecycle, LifecycleEvent::UnloadRequested) {
            *lifecycle = next;
        }
        sink.publish(*lifecycle, Some(machine.phase()), engine, true);
        engine.unload();
        *active_load = LoadConfig::default();
        unloaded = true;
        *lifecycle =
            transition(*lifecycle, LifecycleEvent::UnloadSucceeded).unwrap_or(Lifecycle::Unloaded);
        sink.publish(*lifecycle, Some(machine.phase()), engine, true);
    }

    if abort.load(Ordering::SeqCst) {
        if unloaded {
            let message = rollback(
                engine,
                lifecycle,
                active_load,
                previous.as_deref(),
                &previous_load,
                "switch cancelled",
            );
            finish_switch(events, &mut seq, &mut machine, request_id, &message, aborts);
        } else {
            finish_switch(
                events,
                &mut seq,
                &mut machine,
                request_id,
                "switch cancelled",
                aborts,
            );
        }
        return;
    }

    // Load the target.
    phase_event(
        events,
        &mut seq,
        &mut machine,
        request_id,
        SwitchPhase::Loading,
        "",
    );
    if let Ok(next) = transition(*lifecycle, LifecycleEvent::LoadRequested) {
        *lifecycle = next;
    }
    sink.publish(*lifecycle, Some(machine.phase()), engine, true);

    if let Err(err) = engine.load(&target, &switch_load) {
        *lifecycle = transition(*lifecycle, LifecycleEvent::Failed).unwrap_or(Lifecycle::Failed);
        let reason = format!("failed to load {target}: {err}");
        let message = rollback(
            engine,
            lifecycle,
            active_load,
            previous.as_deref(),
            &previous_load,
            &reason,
        );
        finish_switch(events, &mut seq, &mut machine, request_id, &message, aborts);
        return;
    }
    *active_load = switch_load;
    *lifecycle = transition(*lifecycle, LifecycleEvent::LoadSucceeded).unwrap_or(Lifecycle::Ready);
    sink.publish(*lifecycle, Some(machine.phase()), engine, true);

    if abort.load(Ordering::SeqCst) {
        engine.unload();
        *lifecycle = Lifecycle::Unloaded;
        *active_load = LoadConfig::default();
        let message = rollback(
            engine,
            lifecycle,
            active_load,
            previous.as_deref(),
            &previous_load,
            "switch cancelled",
        );
        finish_switch(events, &mut seq, &mut machine, request_id, &message, aborts);
        return;
    }

    // Warm up the new model before reporting it ready.
    phase_event(
        events,
        &mut seq,
        &mut machine,
        request_id,
        SwitchPhase::Warmup,
        "",
    );
    if let Err(err) = engine.warmup() {
        engine.unload();
        *lifecycle = Lifecycle::Unloaded;
        *active_load = LoadConfig::default();
        let reason = format!("warmup failed: {err}");
        let message = rollback(
            engine,
            lifecycle,
            active_load,
            previous.as_deref(),
            &previous_load,
            &reason,
        );
        finish_switch(events, &mut seq, &mut machine, request_id, &message, aborts);
        return;
    }

    if abort.load(Ordering::SeqCst) {
        engine.unload();
        *lifecycle = Lifecycle::Unloaded;
        *active_load = LoadConfig::default();
        let message = rollback(
            engine,
            lifecycle,
            active_load,
            previous.as_deref(),
            &previous_load,
            "switch cancelled",
        );
        finish_switch(events, &mut seq, &mut machine, request_id, &message, aborts);
        return;
    }

    phase_event(
        events,
        &mut seq,
        &mut machine,
        request_id,
        SwitchPhase::Ready,
        "",
    );
    sink.publish(*lifecycle, None, engine, true);
    aborts.lock().expect("aborts poisoned").remove(request_id);
}

/// Emit a switch phase, validating the move first.
fn phase_event(
    events: &mpsc::Sender<WorkerMessage>,
    seq: &mut Seq,
    machine: &mut SwitchMachine,
    request_id: &str,
    phase: SwitchPhase,
    error: &str,
) {
    if machine.phase() != phase
        && let Err(err) = machine.advance(phase)
    {
        tracing::error!(?err, "invalid switch phase; reporting anyway");
    }
    send_switch(events, seq, request_id, machine.target(), phase, error);
}

/// Emit the terminal failure event and release the switch's abort flag.
fn finish_switch(
    events: &mpsc::Sender<WorkerMessage>,
    seq: &mut Seq,
    machine: &mut SwitchMachine,
    request_id: &str,
    error: &str,
    aborts: &Mutex<HashMap<String, Arc<AtomicBool>>>,
) {
    phase_event(events, seq, machine, request_id, SwitchPhase::Failed, error);
    aborts.lock().expect("aborts poisoned").remove(request_id);
}

fn send_switch(
    events: &mpsc::Sender<WorkerMessage>,
    seq: &mut Seq,
    request_id: &str,
    model_id: &str,
    phase: SwitchPhase,
    error: &str,
) {
    let _ = events.blocking_send(WorkerMessage::event(
        request_id,
        seq.next_seq(),
        worker_message::Body::SwitchEvent(SwitchEvent {
            model_id: model_id.to_owned(),
            phase: phase as i32,
            error: error.to_owned(),
        }),
    ));
}

/// Reload the previous model after a failed switch. Returns the message to
/// report in the terminal event.
fn rollback(
    engine: &mut dyn Engine,
    lifecycle: &mut Lifecycle,
    active_load: &mut LoadConfig,
    previous: Option<&str>,
    previous_load: &LoadConfig,
    reason: &str,
) -> String {
    engine.unload();
    *lifecycle = Lifecycle::Unloaded;
    *active_load = LoadConfig::default();

    let Some(model) = previous else {
        return reason.to_owned();
    };
    match engine.load(model, previous_load) {
        Ok(()) => {
            *lifecycle = Lifecycle::Ready;
            *active_load = previous_load.clone();
            format!("{reason}; rolled back to {model}")
        }
        Err(err) => {
            engine.unload();
            format!("{reason}; rollback to {model} failed: {err}")
        }
    }
}

/// Send without blocking the runner forever: give the consumer
/// [`STALL_TIMEOUT`] before declaring it dead.
fn send_bounded(
    events: &mpsc::Sender<WorkerMessage>,
    mut frame: WorkerMessage,
    abort: &AtomicBool,
) -> Result<(), ()> {
    let deadline = Instant::now() + STALL_TIMEOUT;
    loop {
        match events.try_send(frame) {
            Ok(()) => return Ok(()),
            Err(mpsc::error::TrySendError::Full(returned)) => {
                if abort.load(Ordering::Relaxed) || Instant::now() >= deadline {
                    return Err(());
                }
                frame = returned;
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return Err(()),
        }
    }
}

/// Send a terminal frame (finished/error).
///
/// Unlike token frames this must not be skipped because the generation was
/// aborted: the client waits for it. It still gives up after
/// [`TERMINAL_SEND_TIMEOUT`] so a dead consumer cannot wedge the runner.
fn send_terminal(events: &mpsc::Sender<WorkerMessage>, mut frame: WorkerMessage) -> Result<(), ()> {
    let deadline = Instant::now() + TERMINAL_SEND_TIMEOUT;
    loop {
        match events.try_send(frame) {
            Ok(()) => return Ok(()),
            Err(mpsc::error::TrySendError::Full(returned)) => {
                if Instant::now() >= deadline {
                    return Err(());
                }
                frame = returned;
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return Err(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::MockEngine;
    use crate::lifecycle::Lifecycle;
    use bicycle_protocol::{
        config::LoadConfig,
        v1::{
            BusyPolicy, ErrorCode, GenerateRequest, RuntimeState, SwitchPhase, SwitchRequest,
            WorkerMessage, gen_event, worker_message,
        },
    };
    use std::{sync::atomic::Ordering, time::Duration};
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn status_changes_wake_the_session() {
        let handle = RunnerHandle::spawn(Box::new(MockEngine::default()), 4);
        let (events, mut rx) = mpsc::channel(8);
        handle.set_status_notifier(events);
        let (frames, _frame_rx) = mpsc::channel(8);

        handle
            .load("load-1".into(), "m".into(), 4096, frames)
            .await
            .unwrap();

        // Loading and then Ready are signalled; lifecycle frames are urgent
        // so the session pushes them without waiting for the throttle.
        let urgent = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("a status notification arrives")
            .expect("the event channel stays open");
        assert!(urgent);
        wait_until(&handle, |status| status.lifecycle == Lifecycle::Ready).await;
    }

    fn request() -> GenerateRequest {
        GenerateRequest {
            model_id: "m".into(),
            messages: Vec::new(),
            ..GenerateRequest::default()
        }
    }

    #[tokio::test]
    async fn generate_streams_started_tokens_finished() {
        let handle = RunnerHandle::spawn(Box::new(MockEngine::default()), 4);
        let (tx, mut rx) = mpsc::channel(32);
        handle
            .load("load-1".into(), "m".into(), 4096, tx.clone())
            .await
            .unwrap();

        // Drain the load frames.
        while let Ok(Some(frame)) =
            tokio::time::timeout(Duration::from_millis(500), rx.recv()).await
        {
            if let Some(worker_message::Body::ModelState(state)) = &frame.body
                && state.state == RuntimeState::Ready as i32
            {
                break;
            }
        }

        handle
            .generate("gen-1".into(), request(), tx)
            .await
            .unwrap();
        let mut kinds = Vec::new();
        while let Ok(Some(frame)) =
            tokio::time::timeout(Duration::from_millis(500), rx.recv()).await
        {
            if let Some(worker_message::Body::GenEvent(event)) = frame.body {
                match event.event {
                    Some(gen_event::Event::Started(started)) => {
                        assert!(started.prompt_tokens > 0, "prompt size is reported");
                        assert!(!started.kv_reused, "the mock never reuses KV");
                        kinds.push("started");
                    }
                    Some(gen_event::Event::Token(_)) => kinds.push("token"),
                    Some(gen_event::Event::Finished(_)) => {
                        kinds.push("finished");
                        break;
                    }
                    Some(gen_event::Event::Error(err)) => panic!("unexpected error: {err:?}"),
                    None => {}
                }
            }
        }
        assert_eq!(
            kinds,
            ["started", "token", "token", "token", "token", "finished"]
        );
    }

    #[tokio::test]
    async fn unload_after_a_failed_load_still_releases_the_engine() {
        let engine = MockEngine::default().failing_load("bad");
        let unloads = engine.unloads.clone();
        let handle = RunnerHandle::spawn(Box::new(engine), 4);
        let (tx, mut rx) = mpsc::channel(32);

        handle
            .load("l1".into(), "bad".into(), 4096, tx.clone())
            .await
            .unwrap();
        while let Ok(Some(frame)) =
            tokio::time::timeout(Duration::from_millis(500), rx.recv()).await
        {
            if let Some(worker_message::Body::ModelState(state)) = &frame.body
                && state.state == RuntimeState::Failed as i32
            {
                break;
            }
        }

        let before = unloads.load(Ordering::Relaxed);
        handle.unload("u1".into(), tx).await.unwrap();
        while let Ok(Some(frame)) =
            tokio::time::timeout(Duration::from_millis(500), rx.recv()).await
        {
            if let Some(worker_message::Body::ModelState(state)) = &frame.body
                && state.state == RuntimeState::Unloaded as i32
            {
                break;
            }
        }
        assert!(
            unloads.load(Ordering::Relaxed) > before,
            "the engine is released even when the lifecycle is Failed"
        );
    }

    #[tokio::test]
    async fn queue_full_is_reported() {
        let handle = RunnerHandle::spawn(Box::new(MockEngine::default()), 1);
        let (tx, _rx) = mpsc::channel(8);
        handle
            .load("l1".into(), "m".into(), 4096, tx.clone())
            .await
            .unwrap();
        // The runner may have picked the first command already; keep pushing
        // until the queue rejects one.
        let mut saw_full = false;
        for i in 0..10 {
            if let Err(err) = handle
                .load(format!("l{i}"), "m".into(), 4096, tx.clone())
                .await
            {
                assert_eq!(err, DispatchError::QueueFull);
                saw_full = true;
                break;
            }
        }
        assert!(saw_full, "expected the bounded queue to fill");
    }

    #[tokio::test]
    async fn dropping_a_temporary_clone_does_not_cancel_work() {
        let engine = MockEngine::new(std::iter::repeat_n("x", 6)).slow(Duration::from_millis(10));
        let handle = RunnerHandle::spawn(Box::new(engine), 8);
        let (gen_tx, mut gen_rx) = mpsc::channel(64);
        handle
            .load("load-a".into(), "m".into(), 4096, gen_tx.clone())
            .await
            .unwrap();
        wait_model_ready(&mut gen_rx, "m").await;

        handle
            .generate("gen-1".into(), request(), gen_tx)
            .await
            .unwrap();
        wait_gen_started(&mut gen_rx).await;

        // The Android service ticker clones a status snapshot every second and
        // drops it again: that must never touch in-flight work.
        let snapshot = handle.clone();
        drop(snapshot);

        assert!(matches!(
            gen_terminal(&mut gen_rx).await,
            gen_event::Event::Finished(_)
        ));
    }

    #[tokio::test]
    async fn dropping_the_last_handle_cancels_running_work() {
        let engine = MockEngine::new(std::iter::repeat_n("x", 50)).slow(Duration::from_millis(10));
        let handle = RunnerHandle::spawn(Box::new(engine), 8);
        let (gen_tx, mut gen_rx) = mpsc::channel(64);
        handle
            .load("load-a".into(), "m".into(), 4096, gen_tx.clone())
            .await
            .unwrap();
        wait_model_ready(&mut gen_rx, "m").await;

        handle
            .generate("gen-1".into(), request(), gen_tx)
            .await
            .unwrap();
        wait_gen_started(&mut gen_rx).await;

        // The very last handle going away means the session ended: the
        // runner must not keep decoding for nobody.
        drop(handle);

        assert!(matches!(
            gen_terminal(&mut gen_rx).await,
            gen_event::Event::Error(_)
        ));
    }

    // ------------------------------------------------------------------
    // Switch state machine
    // ------------------------------------------------------------------

    fn switch_request(model: &str, policy: BusyPolicy) -> SwitchRequest {
        SwitchRequest {
            model_id: model.into(),
            on_busy: policy as i32,
            auto_sync: false,
            n_ctx: 0,
        }
    }

    async fn recv_frame(rx: &mut mpsc::Receiver<WorkerMessage>) -> WorkerMessage {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for a frame")
            .expect("runner channel closed")
    }

    async fn wait_model_ready(rx: &mut mpsc::Receiver<WorkerMessage>, model: &str) {
        loop {
            if let Some(worker_message::Body::ModelState(state)) = recv_frame(rx).await.body
                && state.model_id == model
                && state.state == RuntimeState::Ready as i32
            {
                return;
            }
        }
    }

    async fn wait_gen_started(rx: &mut mpsc::Receiver<WorkerMessage>) {
        loop {
            if let Some(worker_message::Body::GenEvent(event)) = recv_frame(rx).await.body
                && matches!(event.event, Some(gen_event::Event::Started(_)))
            {
                return;
            }
        }
    }

    /// Collect switch events up to the terminal phase.
    async fn switch_outcome(
        rx: &mut mpsc::Receiver<WorkerMessage>,
        request_id: &str,
    ) -> (Vec<SwitchPhase>, String) {
        let mut phases = Vec::new();
        loop {
            let frame = recv_frame(rx).await;
            if frame.request_id != request_id {
                continue;
            }
            if let Some(worker_message::Body::SwitchEvent(event)) = frame.body {
                let phase = SwitchPhase::try_from(event.phase).expect("known phase");
                phases.push(phase);
                if phase == SwitchPhase::Ready || phase == SwitchPhase::Failed {
                    return (phases, event.error);
                }
            }
        }
    }

    /// Wait for the terminal generation event.
    async fn gen_terminal(rx: &mut mpsc::Receiver<WorkerMessage>) -> gen_event::Event {
        loop {
            if let Some(worker_message::Body::GenEvent(event)) = recv_frame(rx).await.body
                && let Some(event) = event.event
            {
                match event {
                    gen_event::Event::Finished(_) | gen_event::Event::Error(_) => return event,
                    _ => {}
                }
            }
        }
    }

    async fn wait_until(handle: &RunnerHandle, pred: impl Fn(&RunnerStatus) -> bool) {
        for _ in 0..400 {
            if pred(&handle.status()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("condition not reached; status = {:?}", handle.status());
    }

    /// The terminal event is sent before the runner publishes its final
    /// status, so status assertions must wait for the switch counter to drop.
    async fn wait_switch_done(handle: &RunnerHandle) {
        for _ in 0..400 {
            if !handle.is_switching() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("switch did not finish");
    }

    #[tokio::test]
    async fn switch_swaps_model_and_reports_phases() {
        let handle = RunnerHandle::spawn(Box::new(MockEngine::default()), 8);
        let (tx, mut rx) = mpsc::channel(64);
        handle
            .load("load-a".into(), "a".into(), 4096, tx.clone())
            .await
            .unwrap();
        wait_model_ready(&mut rx, "a").await;

        handle
            .switch("sw-1".into(), switch_request("b", BusyPolicy::Drain), tx)
            .await
            .unwrap();

        let (phases, error) = switch_outcome(&mut rx, "sw-1").await;
        assert_eq!(
            phases,
            [
                SwitchPhase::Draining,
                SwitchPhase::Unloading,
                SwitchPhase::Loading,
                SwitchPhase::Warmup,
                SwitchPhase::Ready,
            ]
        );
        assert!(error.is_empty());
        wait_switch_done(&handle).await;
        assert_eq!(handle.status().active_model.as_deref(), Some("b"));
        assert_eq!(handle.status().lifecycle, Lifecycle::Ready);
        assert!(!handle.is_switching());
    }

    #[tokio::test]
    async fn switch_uses_the_requested_context_and_keeps_the_current_one_by_default() {
        let engine = MockEngine::default();
        let last_load = engine.last_load.clone();
        let handle = RunnerHandle::spawn(Box::new(engine), 8);
        let (tx, mut rx) = mpsc::channel(64);
        handle
            .load("load-a".into(), "a".into(), 4096, tx.clone())
            .await
            .unwrap();
        wait_model_ready(&mut rx, "a").await;
        assert_eq!(last_load.lock().unwrap().n_ctx, 4096);

        // An explicit context wins.
        let mut request = switch_request("b", BusyPolicy::Drain);
        request.n_ctx = 2048;
        handle
            .switch("sw-1".into(), request, tx.clone())
            .await
            .unwrap();
        switch_outcome(&mut rx, "sw-1").await;
        wait_switch_done(&handle).await;
        assert_eq!(last_load.lock().unwrap().n_ctx, 2048);

        // 0 keeps the context of the model being replaced.
        handle
            .switch("sw-2".into(), switch_request("c", BusyPolicy::Drain), tx)
            .await
            .unwrap();
        switch_outcome(&mut rx, "sw-2").await;
        wait_switch_done(&handle).await;
        assert_eq!(last_load.lock().unwrap().n_ctx, 2048);
    }

    #[tokio::test]
    async fn same_model_switch_reloads_when_requested_context_differs() {
        let engine = MockEngine::default();
        let last_load = engine.last_load.clone();
        let unloads = engine.unloads.clone();
        let handle = RunnerHandle::spawn(Box::new(engine), 8);
        let (tx, mut rx) = mpsc::channel(64);
        handle
            .load("load-a".into(), "a".into(), 512, tx.clone())
            .await
            .unwrap();
        wait_model_ready(&mut rx, "a").await;
        assert_eq!(last_load.lock().unwrap().n_ctx, 512);

        // Same model, same n_ctx -> no reload.
        let mut req = switch_request("a", BusyPolicy::Drain);
        req.n_ctx = 512;
        handle.switch("sw-same".into(), req, tx.clone()).await.unwrap();
        let (_, err) = switch_outcome(&mut rx, "sw-same").await;
        assert!(err.is_empty(), "{err}");
        wait_switch_done(&handle).await;
        assert_eq!(unloads.load(std::sync::atomic::Ordering::Relaxed), 0);

        // Same model, different explicit n_ctx -> reload with new context.
        let mut req = switch_request("a", BusyPolicy::Drain);
        req.n_ctx = 8192;
        handle.switch("sw-diff".into(), req, tx).await.unwrap();
        let (_, err) = switch_outcome(&mut rx, "sw-diff").await;
        assert!(err.is_empty(), "{err}");
        wait_switch_done(&handle).await;
        assert_eq!(last_load.lock().unwrap().n_ctx, 8192);
        assert_eq!(unloads.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn load_options_reach_the_engine() {
        let engine = MockEngine::default();
        let last_load = engine.last_load.clone();
        let handle = RunnerHandle::spawn(Box::new(engine), 4);
        let (tx, mut rx) = mpsc::channel(32);
        let options = LoadConfig {
            n_ctx: 2048,
            n_threads: 3,
            n_gpu_layers: 12,
            kv_type: bicycle_protocol::config::KvType::Q4_0,
            use_mmap: true,
            use_mlock: true,
        };
        handle
            .load_with_options("l1".into(), "m".into(), options.clone(), tx)
            .await
            .unwrap();
        wait_model_ready(&mut rx, "m").await;
        assert_eq!(*last_load.lock().unwrap(), options);
    }

    #[tokio::test]
    async fn switch_to_active_model_is_noop() {
        let handle = RunnerHandle::spawn(Box::new(MockEngine::default()), 8);
        let (tx, mut rx) = mpsc::channel(64);
        handle
            .load("load-a".into(), "a".into(), 4096, tx.clone())
            .await
            .unwrap();
        wait_model_ready(&mut rx, "a").await;

        handle
            .switch("sw-1".into(), switch_request("a", BusyPolicy::Drain), tx)
            .await
            .unwrap();
        let (phases, _) = switch_outcome(&mut rx, "sw-1").await;
        assert_eq!(phases, [SwitchPhase::Ready]);
        wait_switch_done(&handle).await;
        assert_eq!(handle.status().active_model.as_deref(), Some("a"));
    }

    #[tokio::test]
    async fn failed_load_rolls_back_previous_model() {
        let handle = RunnerHandle::spawn(Box::new(MockEngine::default().failing_load("bad")), 8);
        let (tx, mut rx) = mpsc::channel(64);
        handle
            .load("load-a".into(), "a".into(), 4096, tx.clone())
            .await
            .unwrap();
        wait_model_ready(&mut rx, "a").await;

        handle
            .switch("sw-1".into(), switch_request("bad", BusyPolicy::Drain), tx)
            .await
            .unwrap();
        let (phases, error) = switch_outcome(&mut rx, "sw-1").await;
        assert_eq!(
            phases,
            [
                SwitchPhase::Draining,
                SwitchPhase::Unloading,
                SwitchPhase::Loading,
                SwitchPhase::Failed,
            ]
        );
        assert!(error.contains("rolled back to a"), "error = {error:?}");
        wait_switch_done(&handle).await;
        assert_eq!(handle.status().active_model.as_deref(), Some("a"));
        assert_eq!(handle.status().lifecycle, Lifecycle::Ready);
    }

    #[tokio::test]
    async fn failed_warmup_rolls_back_previous_model() {
        let handle = RunnerHandle::spawn(Box::new(MockEngine::default().failing_warmup()), 8);
        let (tx, mut rx) = mpsc::channel(64);
        handle
            .load("load-a".into(), "a".into(), 4096, tx.clone())
            .await
            .unwrap();
        wait_model_ready(&mut rx, "a").await;

        handle
            .switch("sw-1".into(), switch_request("b", BusyPolicy::Drain), tx)
            .await
            .unwrap();
        let (phases, error) = switch_outcome(&mut rx, "sw-1").await;
        assert_eq!(
            phases,
            [
                SwitchPhase::Draining,
                SwitchPhase::Unloading,
                SwitchPhase::Loading,
                SwitchPhase::Warmup,
                SwitchPhase::Failed,
            ]
        );
        assert!(error.contains("warmup failed"), "error = {error:?}");
        wait_switch_done(&handle).await;
        assert_eq!(handle.status().active_model.as_deref(), Some("a"));
        assert_eq!(handle.status().lifecycle, Lifecycle::Ready);
    }

    #[tokio::test]
    async fn cancel_policy_aborts_running_generation() {
        let engine = MockEngine::new(std::iter::repeat_n("x", 20)).slow(Duration::from_millis(20));
        let handle = RunnerHandle::spawn(Box::new(engine), 8);
        let (gen_tx, mut gen_rx) = mpsc::channel(64);
        let (sw_tx, mut sw_rx) = mpsc::channel(64);
        handle
            .load("load-a".into(), "a".into(), 4096, gen_tx.clone())
            .await
            .unwrap();
        wait_model_ready(&mut gen_rx, "a").await;

        handle
            .generate(
                "gen-1".into(),
                GenerateRequest {
                    model_id: "a".into(),
                    ..Default::default()
                },
                gen_tx,
            )
            .await
            .unwrap();
        wait_gen_started(&mut gen_rx).await;

        handle
            .switch(
                "sw-1".into(),
                switch_request("b", BusyPolicy::Cancel),
                sw_tx,
            )
            .await
            .unwrap();
        let (phases, _) = switch_outcome(&mut sw_rx, "sw-1").await;
        assert_eq!(phases.last(), Some(&SwitchPhase::Ready));

        assert!(matches!(
            gen_terminal(&mut gen_rx).await,
            gen_event::Event::Error(_)
        ));
    }

    #[tokio::test]
    async fn drain_timeout_force_cancels_generation() {
        let engine = MockEngine::new(std::iter::repeat_n("x", 50)).slow(Duration::from_millis(20));
        let handle = RunnerHandle::spawn(Box::new(engine), 8);
        let (gen_tx, mut gen_rx) = mpsc::channel(64);
        let (sw_tx, mut sw_rx) = mpsc::channel(64);
        handle
            .load("load-a".into(), "a".into(), 4096, gen_tx.clone())
            .await
            .unwrap();
        wait_model_ready(&mut gen_rx, "a").await;

        handle
            .generate(
                "gen-1".into(),
                GenerateRequest {
                    model_id: "a".into(),
                    ..Default::default()
                },
                gen_tx,
            )
            .await
            .unwrap();
        wait_gen_started(&mut gen_rx).await;

        handle
            .switch_with_timeout(
                "sw-1".into(),
                switch_request("b", BusyPolicy::Drain),
                sw_tx,
                Duration::from_millis(50),
            )
            .await
            .unwrap();
        let (phases, _) = switch_outcome(&mut sw_rx, "sw-1").await;
        assert_eq!(phases.last(), Some(&SwitchPhase::Ready));
        assert!(matches!(
            gen_terminal(&mut gen_rx).await,
            gen_event::Event::Error(_)
        ));
    }

    #[tokio::test]
    async fn queue_policy_lets_generation_finish() {
        let engine = MockEngine::new(std::iter::repeat_n("x", 5)).slow(Duration::from_millis(20));
        let handle = RunnerHandle::spawn(Box::new(engine), 8);
        let (gen_tx, mut gen_rx) = mpsc::channel(64);
        let (sw_tx, mut sw_rx) = mpsc::channel(64);
        handle
            .load("load-a".into(), "a".into(), 4096, gen_tx.clone())
            .await
            .unwrap();
        wait_model_ready(&mut gen_rx, "a").await;

        handle
            .generate(
                "gen-1".into(),
                GenerateRequest {
                    model_id: "a".into(),
                    ..Default::default()
                },
                gen_tx,
            )
            .await
            .unwrap();
        wait_gen_started(&mut gen_rx).await;

        handle
            .switch("sw-1".into(), switch_request("b", BusyPolicy::Queue), sw_tx)
            .await
            .unwrap();
        let (phases, _) = switch_outcome(&mut sw_rx, "sw-1").await;
        assert_eq!(phases.last(), Some(&SwitchPhase::Ready));
        assert!(matches!(
            gen_terminal(&mut gen_rx).await,
            gen_event::Event::Finished(_)
        ));
    }

    #[tokio::test]
    async fn stop_cancels_queued_generation() {
        let engine = MockEngine::new(std::iter::repeat_n("x", 5)).slow(Duration::from_millis(20));
        let handle = RunnerHandle::spawn(Box::new(engine), 8);
        let (gen_tx, mut gen_rx) = mpsc::channel(64);
        handle
            .load("load-a".into(), "a".into(), 4096, gen_tx.clone())
            .await
            .unwrap();
        wait_model_ready(&mut gen_rx, "a").await;

        let request = || GenerateRequest {
            model_id: "a".into(),
            ..Default::default()
        };
        handle
            .generate("gen-1".into(), request(), gen_tx.clone())
            .await
            .unwrap();
        wait_gen_started(&mut gen_rx).await;
        // Queued behind gen-1, then cancelled before it starts.
        handle
            .generate("gen-2".into(), request(), gen_tx)
            .await
            .unwrap();
        handle.stop("gen-2");

        assert!(matches!(
            gen_terminal(&mut gen_rx).await,
            gen_event::Event::Finished(_)
        ));
        match gen_terminal(&mut gen_rx).await {
            gen_event::Event::Error(err) => {
                assert_eq!(err.code, ErrorCode::Cancelled as i32);
            }
            other => panic!("expected cancellation, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn stop_cancels_switch_and_rolls_back() {
        let handle = RunnerHandle::spawn(
            Box::new(MockEngine::default().slow_load(Duration::from_millis(200))),
            8,
        );
        let (gen_tx, mut gen_rx) = mpsc::channel(64);
        let (sw_tx, mut sw_rx) = mpsc::channel(64);
        handle
            .load("load-a".into(), "a".into(), 4096, gen_tx)
            .await
            .unwrap();
        wait_model_ready(&mut gen_rx, "a").await;

        handle
            .switch("sw-1".into(), switch_request("b", BusyPolicy::Drain), sw_tx)
            .await
            .unwrap();
        assert!(handle.is_switching());
        wait_until(&handle, |status| {
            status.switch_phase == Some(SwitchPhase::Loading)
        })
        .await;
        handle.stop("sw-1");

        let (phases, error) = switch_outcome(&mut sw_rx, "sw-1").await;
        assert_eq!(phases.last(), Some(&SwitchPhase::Failed));
        assert!(error.contains("cancelled"), "error = {error:?}");
        wait_switch_done(&handle).await;
        assert_eq!(handle.status().active_model.as_deref(), Some("a"));
        assert_eq!(handle.status().lifecycle, Lifecycle::Ready);
    }
}

#[cfg(test)]
mod observe_tests {
    use super::*;
    use crate::engine::MockEngine;

    #[tokio::test]
    async fn observe_engine_publishes_external_load_and_params() {
        let handle = RunnerHandle::spawn(Box::new(MockEngine::default()), 8);
        let (ev_tx, mut ev_rx) = mpsc::channel(8);
        handle.set_status_notifier(ev_tx);
        let params = InferenceParams {
            n_ctx: 8192,
            n_threads: 6,
            kv_type: "q8_0".into(),
            ..Default::default()
        };
        handle.observe_engine(Some("external-model".into()), Some(params.clone()));
        let notified = tokio::time::timeout(Duration::from_secs(1), ev_rx.recv())
            .await
            .expect("status notification")
            .expect("notifier open");
        assert!(notified);
        assert_eq!(
            handle.status().active_model.as_deref(),
            Some("external-model")
        );
        assert_eq!(handle.status().lifecycle, Lifecycle::Ready);
        assert_eq!(handle.engine_params(), Some(params));

        handle.observe_engine(None, None);
        assert_eq!(handle.status().active_model, None);
        assert_eq!(handle.status().lifecycle, Lifecycle::Unloaded);
        assert_eq!(handle.engine_params(), None);
    }

    async fn recv_model_terminal(
        rx: &mut mpsc::Receiver<WorkerMessage>,
        want_state: RuntimeState,
    ) -> ModelState {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let frame = rx.recv().await.expect("runner events open");
                if let Some(worker_message::Body::ModelState(state)) = frame.body
                    && state.state == want_state as i32
                {
                    return state;
                }
            }
        })
        .await
        .expect("model state frame timed out")
    }

    #[tokio::test]
    async fn load_switch_and_unload_update_engine_params() {
        use bicycle_protocol::config::{KvType, LoadConfig};
        use bicycle_protocol::v1::{BusyPolicy, SwitchRequest};

        let handle = RunnerHandle::spawn(Box::new(MockEngine::default()), 8);
        let (ev_tx, mut ev_rx) = mpsc::channel(32);

        let options = LoadConfig {
            n_ctx: 4096,
            n_threads: 6,
            kv_type: KvType::Q4_0,
            use_mmap: true,
            use_mlock: false,
            ..LoadConfig::default()
        };
        handle
            .load_with_options("load-1".into(), "m1".into(), options, ev_tx.clone())
            .await
            .expect("queue load");
        recv_model_terminal(&mut ev_rx, RuntimeState::Ready).await;

        let params = handle.engine_params().expect("params after load");
        assert_eq!(params.n_ctx, 4096);
        assert_eq!(params.n_threads, 6);
        assert_eq!(params.kv_type, "q4_0");
        assert_eq!(params.load_mode, "mmap");

        // Switch with a new context: reported params follow the new load.
        handle
            .switch(
                "switch-1".into(),
                SwitchRequest {
                    model_id: "m2".into(),
                    on_busy: BusyPolicy::Drain as i32,
                    auto_sync: false,
                    n_ctx: 2048,
                },
                ev_tx.clone(),
            )
            .await
            .expect("queue switch");
        // Drain frames until switch Ready event arrives.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let frame = ev_rx.recv().await.expect("runner events open");
                if let Some(worker_message::Body::SwitchEvent(ev)) = frame.body
                    && ev.phase == SwitchPhase::Ready as i32
                {
                    break;
                }
            }
        })
        .await
        .expect("switch finished");
        let params = handle.engine_params().expect("params after switch");
        assert_eq!(handle.status().active_model.as_deref(), Some("m2"));
        assert_eq!(params.n_ctx, 2048);

        handle
            .unload("unload-1".into(), ev_tx)
            .await
            .expect("queue unload");
        recv_model_terminal(&mut ev_rx, RuntimeState::Unloaded).await;
        assert_eq!(handle.engine_params(), None);
        assert_eq!(handle.status().active_model, None);
    }
}
