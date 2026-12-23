//! Off-context store for full tool outputs.
//!
//! The model sees a short preview and an observation id; the complete text
//! stays here until it is evicted by age or size. This is what keeps a large
//! `read_file` or MCP result from consuming the whole context window.

use std::collections::VecDeque;

use super::budget::{estimate_tokens, truncate_to_tokens};

/// Default number of retained observations.
pub const DEFAULT_MAX_ENTRIES: usize = 64;
/// Default retained bytes across all observations.
pub const DEFAULT_MAX_BYTES: usize = 8 * 1024 * 1024;

/// One stored tool output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub id: String,
    pub text: String,
    pub tokens: usize,
}

/// Bounded FIFO store of tool outputs.
#[derive(Debug, Clone)]
pub struct ObservationStore {
    entries: VecDeque<Observation>,
    bytes: usize,
    max_entries: usize,
    max_bytes: usize,
    next_id: u64,
}

impl Default for ObservationStore {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_ENTRIES, DEFAULT_MAX_BYTES)
    }
}

impl ObservationStore {
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            bytes: 0,
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(1),
            next_id: 0,
        }
    }

    /// Store `text`, evicting old entries until it fits. Returns its id.
    pub fn put(&mut self, text: impl Into<String>) -> String {
        let mut text = text.into();
        if text.len() > self.max_bytes {
            text = truncate_bytes(&text, self.max_bytes);
        }
        while (!self.entries.is_empty())
            && (self.entries.len() >= self.max_entries
                || self.bytes.saturating_add(text.len()) > self.max_bytes)
        {
            if let Some(old) = self.entries.pop_front() {
                self.bytes = self.bytes.saturating_sub(old.text.len());
            }
        }
        let id = format!("obs-{}", self.next_id);
        self.next_id += 1;
        let tokens = estimate_tokens(&text);
        self.bytes = self.bytes.saturating_add(text.len());
        self.entries.push_back(Observation {
            id: id.clone(),
            text,
            tokens,
        });
        id
    }

    pub fn get(&self, id: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| entry.text.as_str())
    }

    /// Bounded excerpt of one observation, suitable for the prompt.
    pub fn preview(&self, id: &str, max_tokens: usize) -> Option<String> {
        let text = self.get(id)?;
        let preview = truncate_to_tokens(text, max_tokens);
        Some(if preview.len() < text.len() {
            format!(
                "{preview}\n（已截断，完整内容 {id} 共 {} tokens）",
                estimate_tokens(text)
            )
        } else {
            preview
        })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|entry| entry.id.as_str())
    }
}

fn truncate_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_are_capped_by_count_and_bytes() {
        let mut store = ObservationStore::new(2, 100);
        let a = store.put("a".repeat(40));
        let b = store.put("b".repeat(40));
        assert_eq!(store.len(), 2);
        let c = store.put("c".repeat(40));
        assert_eq!(store.len(), 2, "oldest entry is evicted by count");
        assert!(store.get(&a).is_none());
        assert!(store.get(&b).is_some());
        assert!(store.get(&c).is_some());

        let mut bytes = ObservationStore::new(10, 50);
        bytes.put("x".repeat(40));
        bytes.put("y".repeat(40));
        assert_eq!(bytes.len(), 1, "byte budget evicts before inserting");
        assert!(bytes.bytes() <= 50);
    }

    #[test]
    fn preview_is_bounded_and_keeps_the_full_text_available() {
        let mut store = ObservationStore::default();
        let id = store.put("字".repeat(1000));
        let preview = store.preview(&id, 50).unwrap();
        assert!(estimate_tokens(&preview) < 100);
        assert!(preview.contains("已截断"));
        assert_eq!(store.get(&id).unwrap().chars().count(), 1000);
        assert!(store.preview("missing", 10).is_none());
    }
}
