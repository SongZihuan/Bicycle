//! Server-sent events plumbing shared by OpenAI-compatible streams.

use axum::response::sse::Event;
use bicycle_protocol::openai::Stop;

/// Holds back the tail of the stream that could still become a stop sequence.
pub struct StopBuffer<'a> {
    stop: Option<&'a Stop>,
    pending: String,
    matched: Option<String>,
}

impl<'a> StopBuffer<'a> {
    pub fn new(stop: Option<&'a Stop>) -> Self {
        Self {
            stop,
            pending: String::new(),
            matched: None,
        }
    }

    /// The stop sequence matched by the last `push` that returned `true`.
    pub fn matched(&self) -> Option<&str> {
        self.matched.as_deref()
    }

    /// Feed a token; returns the safe output and whether a stop sequence was hit.
    pub fn push(&mut self, text: &str) -> (String, bool) {
        self.pending.push_str(text);
        let Some(stop) = self.stop else {
            return (std::mem::take(&mut self.pending), false);
        };
        if let Some(index) = stop.find(&self.pending) {
            let out = self.pending[..index].to_owned();
            self.matched = stop.matched(&self.pending);
            self.pending.clear();
            return (out, true);
        }
        let hold = stop.max_len().saturating_sub(1);
        let mut split = self.pending.len().saturating_sub(hold);
        while split < self.pending.len() && !self.pending.is_char_boundary(split) {
            split += 1;
        }
        let out = self.pending[..split].to_owned();
        self.pending = self.pending[split..].to_owned();
        (out, false)
    }

    /// Remaining text when the generation ends without a stop match.
    pub fn flush(&mut self) -> String {
        std::mem::take(&mut self.pending)
    }
}

pub(crate) fn sse_json<T: serde::Serialize>(value: &T) -> Event {
    Event::default().data(serde_json::to_string(value).expect("OpenAI types serialize"))
}
