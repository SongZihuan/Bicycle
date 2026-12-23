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
    /// Origin of the stored text, e.g. `read_file` or `user_input`.
    pub source: String,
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
        self.put_with_source(text, "context")
    }

    /// Store `text` with a provenance label such as the producing tool name.
    pub fn put_with_source(
        &mut self,
        text: impl Into<String>,
        source: impl Into<String>,
    ) -> String {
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
            source: source.into(),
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

    /// All retained observations in insertion order (oldest first).
    pub fn iter(&self) -> std::collections::vec_deque::Iter<'_, Observation> {
        self.entries.iter()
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

/// Bounded, line-numbered excerpt of a stored observation.
///
/// With `query`, returns windows around the lines that best match the query so
/// a small model does not have to page through a huge file blind. Without
/// `query`, returns lines starting at `start_line` (1-based) up to `max_tokens`,
/// reporting the range and the next `start_line` for paging.
pub fn observation_excerpt(
    text: &str,
    start_line: Option<usize>,
    query: Option<&str>,
    max_tokens: usize,
) -> String {
    let max_tokens = max_tokens.max(32);
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();

    if let Some(query) = query.map(str::trim).filter(|q| !q.is_empty()) {
        let terms = super::recall::tokenize(query);
        let query_lower = query.to_lowercase();
        let mut scores: Vec<usize> = Vec::with_capacity(total);
        let mut hit_count = 0usize;
        for line in &lines {
            let lower = line.to_lowercase();
            let mut score = 0usize;
            if !query_lower.is_empty() && lower.contains(&query_lower) {
                score += 10;
            }
            for token in &terms {
                if token.chars().count() >= 2 && lower.contains(&token.to_lowercase()) {
                    score += 1;
                }
            }
            if score > 0 {
                hit_count += 1;
            }
            scores.push(score);
        }
        if hit_count == 0 {
            return format!(
                "（未找到包含“{query}”的内容；共 {total} 行，可去掉 query 或用 start_line 分页查看）"
            );
        }

        // Merge overlapping ±2-line windows around the best hits, strongest first.
        let mut anchors: Vec<usize> = (0..total).filter(|&i| scores[i] > 0).collect();
        anchors.sort_by(|&a, &b| scores[b].cmp(&scores[a]).then(a.cmp(&b)));
        let mut covered = vec![false; total];
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        for anchor in anchors {
            if covered[anchor] {
                continue;
            }
            let s = anchor.saturating_sub(2);
            let e = (anchor + 3).min(total);
            for flag in &mut covered[s..e] {
                *flag = true;
            }
            ranges.push((s, e));
        }
        ranges.sort_by_key(|r| r.0);

        let mut out = String::new();
        let mut used = estimate_tokens(query);
        for (s, e) in ranges {
            let mut block = String::new();
            for (idx, line) in lines.iter().enumerate().take(e).skip(s) {
                block.push_str(&format_line_row(line, idx + 1));
                block.push('\n');
            }
            let cost = estimate_tokens(&block) + 4;
            if used + cost > max_tokens && !out.is_empty() {
                break;
            }
            if !out.is_empty() {
                out.push_str("…\n");
            }
            let budget_left = max_tokens.saturating_sub(used).max(16);
            let bounded = super::budget::truncate_to_tokens(block.trim_end(), budget_left);
            used = used.saturating_add(estimate_tokens(&bounded) + 4);
            out.push_str(&bounded);
        }
        out.insert_str(
            0,
            &format!("（共 {total} 行，命中 {hit_count} 行，匹配片段如下）\n"),
        );
        return out;
    }

    let start = start_line.unwrap_or(1).max(1).min(total.max(1));
    let start_idx = start.saturating_sub(1).min(total.saturating_sub(1));
    if total == 0 {
        return "（空输出）".to_owned();
    }
    let mut body = String::new();
    let mut body_tokens = 0usize;
    let mut end_idx = start_idx;
    for (idx, line) in lines.iter().enumerate().take(total).skip(start_idx) {
        let row = format!("{}\n", format_line_row(line, idx + 1));
        let cost = estimate_tokens(&row);
        if !body.is_empty() && body_tokens + cost > max_tokens.saturating_sub(40) {
            break;
        }
        body_tokens += cost;
        if body.is_empty() && cost > max_tokens.saturating_sub(40) {
            body.push_str(&super::budget::truncate_to_tokens(
                &row,
                max_tokens.saturating_sub(40),
            ));
            end_idx = idx;
            break;
        }
        body.push_str(&row);
        end_idx = idx;
    }
    let footer = if end_idx + 1 < total {
        format!(
            "\n（观察记录第 {start}-{} 段 / 共 {total} 段；续读用 start_line={}，或按 query 查关键词）",
            end_idx + 1,
            end_idx + 2
        )
    } else if total == 1 {
        String::new()
    } else {
        format!(
            "\n（观察记录第 {start}-{} 段 / 共 {total} 段，已到末尾）",
            end_idx + 1
        )
    };
    format!("{}{footer}", body.trim_end())
}

fn format_line_row(line: &str, slot: usize) -> String {
    if has_line_prefix(line) {
        line.to_owned()
    } else {
        format!("L{slot}: {line}")
    }
}

fn has_line_prefix(line: &str) -> bool {
    let trimmed = line.trim_start();
    let Some(rest) = trimmed.strip_prefix('L') else {
        return false;
    };
    let digits: usize = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    digits > 0 && rest[digits..].starts_with(": ")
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
