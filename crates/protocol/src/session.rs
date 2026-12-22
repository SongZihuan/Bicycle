//! Helpers for the multiplexed worker session (`Connect`).
//!
//! Every logical request carries a `request_id`; streamed frames additionally
//! carry a per-request `seq` starting at 1. Session-level frames (hello,
//! heartbeat, status) leave both empty.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::v1::{RouterMessage, WorkerMessage, router_message, worker_message};

/// Generate a fresh UUID v4 request id (lowercase, hyphenated 36-char string).
pub fn new_request_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Per-request sequence counter for streamed frames.
#[derive(Debug, Clone, Default)]
pub struct Seq(u64);

impl Seq {
    /// Next sequence number (first call returns 1).
    pub fn next(&mut self) -> u64 {
        self.0 += 1;
        self.0
    }
}

impl WorkerMessage {
    /// Session-level frame: no request id, no sequence.
    pub fn session(body: worker_message::Body) -> Self {
        Self {
            request_id: String::new(),
            seq: 0,
            body: Some(body),
        }
    }

    /// Streamed event belonging to one logical request.
    pub fn event(request_id: impl Into<String>, seq: u64, body: worker_message::Body) -> Self {
        Self {
            request_id: request_id.into(),
            seq,
            body: Some(body),
        }
    }
}

impl RouterMessage {
    /// Request frame addressed to one worker.
    pub fn request(request_id: impl Into<String>, body: router_message::Body) -> Self {
        Self {
            request_id: request_id.into(),
            body: Some(body),
        }
    }

    /// Session-level frame: no request id, no sequence.
    pub fn session(body: router_message::Body) -> Self {
        Self {
            request_id: String::new(),
            body: Some(body),
        }
    }
}

/// Remembers recently seen request ids so retried requests can be ignored.
///
/// Bounded by both capacity and age (the worker keeps the most recent ids for
/// a short window, per the protocol's idempotency rules).
#[derive(Debug)]
pub struct DedupeWindow {
    capacity: usize,
    ttl: Duration,
    entries: VecDeque<(String, Instant)>,
}

impl DedupeWindow {
    pub fn new(capacity: usize, ttl: Duration) -> Self {
        Self {
            capacity,
            ttl,
            entries: VecDeque::new(),
        }
    }

    /// Record `id` and report whether it was already seen within the window.
    pub fn check(&mut self, id: &str, now: Instant) -> bool {
        self.prune(now);
        if self.entries.iter().any(|(seen, _)| seen == id) {
            return true;
        }
        self.entries.push_back((id.to_owned(), now));
        while self.entries.len() > self.capacity {
            self.entries.pop_front();
        }
        false
    }

    fn prune(&mut self, now: Instant) {
        while let Some((_, at)) = self.entries.front() {
            if now.duration_since(*at) > self.ttl {
                self.entries.pop_front();
            } else {
                break;
            }
        }
    }
}
