//! Router-level cumulative generation counters backing Prometheus `GET /metrics`.
//!
//! All counters are driven by the shared chat pump (`chat::next_event`), so
//! every local generation surface (chat, completions, Responses, Anthropic
//! messages, KB and native `/completion`) contributes consistently. Per-request
//! wall-clock anchors live in a small bounded map keyed by `request_id`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

static PROCESS_START_UNIX: LazyLock<i64> =
    LazyLock::new(|| bicycle_protocol::time::now_unix() as i64);
static PROCESS_START_INSTANT: LazyLock<Instant> = LazyLock::new(Instant::now);

static PROMPT_TOKENS: AtomicU64 = AtomicU64::new(0);
static TOKENS_PREDICTED: AtomicU64 = AtomicU64::new(0);
static PROMPT_MS: AtomicU64 = AtomicU64::new(0);
static PREDICTED_MS: AtomicU64 = AtomicU64::new(0);
static N_DECODE: AtomicU64 = AtomicU64::new(0);
static N_TOKENS_MAX: AtomicU64 = AtomicU64::new(0);

const MAX_TRACKED_GENERATIONS: usize = 256;
const STALE_TRACK_AGE: Duration = Duration::from_secs(600);

struct GenTiming {
    started: Instant,
    last_tick: Instant,
    prompt_tokens: u32,
    predicted: u32,
}

static TIMINGS: LazyLock<Mutex<HashMap<String, GenTiming>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Track entry into `next_event` for one generation; idempotent per `request_id`.
pub fn track_poll(request_id: &str) {
    let now = Instant::now();
    let mut map = TIMINGS.lock().expect("metrics timings lock poisoned");
    if let Some(timing) = map.get_mut(request_id) {
        timing.last_tick = now;
        return;
    }
    if map.len() >= MAX_TRACKED_GENERATIONS {
        map.retain(|_, timing| now.duration_since(timing.last_tick) < STALE_TRACK_AGE);
    }
    map.insert(
        request_id.to_owned(),
        GenTiming {
            started: now,
            last_tick: now,
            prompt_tokens: 0,
            predicted: 0,
        },
    );
}

/// Record a prompt prefill completion reported by a worker.
pub fn record_started(request_id: &str, prompt_tokens: u32) {
    let now = Instant::now();
    PROMPT_TOKENS.fetch_add(u64::from(prompt_tokens), Ordering::Relaxed);
    let mut map = TIMINGS.lock().expect("metrics timings lock poisoned");
    if let Some(timing) = map.get_mut(request_id) {
        let prompt_ms = now.saturating_duration_since(timing.started).as_millis() as u64;
        PROMPT_MS.fetch_add(prompt_ms, Ordering::Relaxed);
        timing.last_tick = now;
        timing.prompt_tokens = prompt_tokens;
        update_max(
            &N_TOKENS_MAX,
            u64::from(timing.prompt_tokens.saturating_add(timing.predicted)),
        );
    }
}

/// Record one generated token piece and the wall time elapsed since the last tick.
pub fn record_token(request_id: &str) {
    TOKENS_PREDICTED.fetch_add(1, Ordering::Relaxed);
    N_DECODE.fetch_add(1, Ordering::Relaxed);
    let now = Instant::now();
    let mut map = TIMINGS.lock().expect("metrics timings lock poisoned");
    if let Some(timing) = map.get_mut(request_id) {
        let decode_ms = now.saturating_duration_since(timing.last_tick).as_millis() as u64;
        PREDICTED_MS.fetch_add(decode_ms, Ordering::Relaxed);
        timing.last_tick = now;
        timing.predicted = timing.predicted.saturating_add(1);
        update_max(
            &N_TOKENS_MAX,
            u64::from(timing.prompt_tokens.saturating_add(timing.predicted)),
        );
    }
}

/// Remove per-generation tracking once a generation reaches a terminal event.
pub fn record_done(request_id: &str) {
    TIMINGS
        .lock()
        .expect("metrics timings lock poisoned")
        .remove(request_id);
}

/// Process start time in unix seconds (for the `Process-Start-Time-Unix` header).
pub fn process_start_unix() -> i64 {
    *PROCESS_START_UNIX
}

/// Seconds since the router process metrics clock started.
pub fn process_uptime_seconds() -> f64 {
    PROCESS_START_INSTANT.elapsed().as_secs_f64()
}

fn update_max(target: &AtomicU64, value: u64) {
    let mut current = target.load(Ordering::Relaxed);
    while value > current {
        match target.compare_exchange_weak(current, value, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(observed) => current = observed,
        }
    }
}

/// Snapshot of the cumulative counters for rendering Prometheus text.
#[derive(Debug, Clone, Copy, Default)]
pub struct MetricsSnapshot {
    pub prompt_tokens_total: u64,
    pub tokens_predicted_total: u64,
    pub prompt_seconds_total: f64,
    pub tokens_predicted_seconds_total: f64,
    pub n_decode_total: u64,
    pub n_tokens_max: u64,
}

pub fn snapshot() -> MetricsSnapshot {
    MetricsSnapshot {
        prompt_tokens_total: PROMPT_TOKENS.load(Ordering::Relaxed),
        tokens_predicted_total: TOKENS_PREDICTED.load(Ordering::Relaxed),
        prompt_seconds_total: PROMPT_MS.load(Ordering::Relaxed) as f64 / 1e3,
        tokens_predicted_seconds_total: PREDICTED_MS.load(Ordering::Relaxed) as f64 / 1e3,
        n_decode_total: N_DECODE.load(Ordering::Relaxed),
        n_tokens_max: N_TOKENS_MAX.load(Ordering::Relaxed),
    }
}
