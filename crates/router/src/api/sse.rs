//! Server-sent events plumbing shared by OpenAI-compatible streams.

use axum::response::sse::Event;
use bicycle_protocol::openai::{self, Stop};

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
        if let Some(index) = openai::stop_find(stop, &self.pending) {
            let out = self.pending[..index].to_owned();
            self.matched = openai::stop_matched(stop, &self.pending);
            self.pending.clear();
            return (out, true);
        }
        let hold = openai::stop_max_len(stop).saturating_sub(1);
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

#[cfg(test)]
mod tests {
    use super::*;
    use bicycle_protocol::openai::Stop;

    #[test]
    fn stop_buffer_holds_back_partial_sequences() {
        let stop = Stop::String("END".into());
        let mut buffer = StopBuffer::new(Some(&stop));
        assert_eq!(buffer.push("hello E"), ("hello".to_owned(), false));
        assert_eq!(buffer.push("ND"), (" ".to_owned(), true));
    }

    #[test]
    fn stop_buffer_flushes_tail_when_generation_ends() {
        let stop = Stop::StringArray(vec!["STOP".into(), "HALT".into()]);
        let mut buffer = StopBuffer::new(Some(&stop));
        assert_eq!(buffer.push("abc"), (String::new(), false));
        assert_eq!(buffer.flush(), "abc");
    }

    #[test]
    fn stop_buffer_without_stop_passes_everything() {
        let mut buffer = StopBuffer::new(None);
        assert_eq!(buffer.push("abc"), ("abc".to_owned(), false));
    }

    #[test]
    fn stop_buffer_respects_utf8_boundaries() {
        let stop = Stop::String("END".into());
        let mut buffer = StopBuffer::new(Some(&stop));
        assert_eq!(buffer.push("你"), ("你".to_owned(), false));
    }
}
