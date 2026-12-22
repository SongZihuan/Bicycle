//! Helpers for the multiplexed worker session (`Connect`).
//!
//! Every logical request carries a `request_id`; streamed frames additionally
//! carry a per-request `seq` starting at 1. Session-level frames (hello,
//! heartbeat, status) leave both empty.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::v1::{RouterMessage, WorkerMessage, router_message, worker_message};

/// Length of a request id in bytes (128-bit, hex encoded).
pub const REQUEST_ID_BYTES: usize = 16;

/// Generate a fresh 128-bit request id, hex encoded.
pub fn new_request_id() -> String {
    use rand::RngCore;

    let mut buf = [0u8; REQUEST_ID_BYTES];
    rand::rng().fill_bytes(&mut buf);
    let mut out = String::with_capacity(REQUEST_ID_BYTES * 2);
    for byte in buf {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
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

#[cfg(test)]
mod tests {
    use prost::Message as _;

    use super::*;
    use crate::v1::{Capabilities, ErrorCode, Hello, HelloAck, Ping, RequestError};

    #[test]
    fn request_ids_are_unique_hex() {
        let a = new_request_id();
        let b = new_request_id();
        assert_eq!(a.len(), REQUEST_ID_BYTES * 2);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn seq_starts_at_one() {
        let mut seq = Seq::default();
        assert_eq!(seq.next(), 1);
        assert_eq!(seq.next(), 2);
    }

    #[test]
    fn frames_roundtrip() {
        let hello = WorkerMessage::session(worker_message::Body::Hello(Hello {
            device_id: "phone-1".into(),
            client_name: "Pixel".into(),
            protocol_version: 1,
            client_nonce: vec![1, 2, 3],
            pairing_secret: "secret".into(),
            device_token: String::new(),
            discovered: false,
            pair_request: false,
            caps: Some(Capabilities {
                installed_models: vec!["qwen".into()],
                ram_free_bytes: 1 << 30,
                disk_free_bytes: 2 << 30,
                backend: 1,
                max_context: 8192,
                llama_cpp_build: "b6000".into(),
                platform: "android".into(),
                os_version: "Android 14 (SDK 34)".into(),
                device_model: "Pixel 8".into(),
                manufacturer: "Google".into(),
                app_version: "0.1.0 (1)".into(),
                cpu_abi: "arm64-v8a".into(),
                default_model: "qwen".into(),
                supports_embeddings: true,
            }),
        }));
        let bytes = hello.encode_to_vec();
        assert_eq!(WorkerMessage::decode(&*bytes).unwrap(), hello);

        let ping = RouterMessage::request(
            "req-1",
            router_message::Body::Ping(Ping { sent_unix_ms: 42 }),
        );
        let bytes = ping.encode_to_vec();
        assert_eq!(RouterMessage::decode(&*bytes).unwrap(), ping);

        let ack = RouterMessage::request(
            "req-1",
            router_message::Body::HelloAck(HelloAck {
                router_id: "pc".into(),
                router_name: "Dev-PC".into(),
                protocol_version: 1,
                server_nonce: vec![9],
                heartbeat_secs: 10,
                issued_device_token: String::new(),
            }),
        );
        assert_eq!(RouterMessage::decode(&*ack.encode_to_vec()).unwrap(), ack);

        let err = WorkerMessage::event(
            "req-1",
            2,
            worker_message::Body::Error(RequestError {
                code: ErrorCode::Protocol as i32,
                message: "unsupported".into(),
                retryable: false,
            }),
        );
        assert_eq!(WorkerMessage::decode(&*err.encode_to_vec()).unwrap(), err);
    }

    #[test]
    fn unknown_fields_are_ignored() {
        // A field added by a newer peer (number 999) must not break decoding.
        let ping =
            RouterMessage::request("r", router_message::Body::Ping(Ping { sent_unix_ms: 1 }));
        let mut bytes = ping.encode_to_vec();
        // Append an unknown varint field: tag = (999 << 3) | 0.
        bytes.extend_from_slice(&[0xB8, 0x3E, 0x07]);
        let decoded = RouterMessage::decode(&*bytes).unwrap();
        assert_eq!(decoded.request_id, "r");
    }

    #[test]
    fn dedupe_window_forgets_by_capacity_and_age() {
        let ttl = Duration::from_secs(600);
        let mut window = DedupeWindow::new(2, ttl);
        let now = Instant::now();

        assert!(!window.check("a", now));
        assert!(window.check("a", now));
        assert!(!window.check("b", now));
        // Capacity 2: "a" is evicted by "c".
        assert!(!window.check("c", now));
        assert!(!window.check("a", now));

        // Age: everything expires after the ttl.
        let later = now + Duration::from_secs(601);
        assert!(!window.check("c", later));
    }
}
