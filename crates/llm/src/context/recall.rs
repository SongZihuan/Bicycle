//! Pure-Rust lexical recall over evicted history and off-context tool outputs.
//!
//! On-device small models cannot carry an embedding model or a vector database
//! just to find an earlier tool result. This index uses BM25-style term scoring
//! over ASCII words and CJK bigrams — CPU-only, zero model calls, bounded
//! memory — and extracts the snippet around the best matching lines rather than
//! always returning the start of a long document.

use std::collections::{HashMap, VecDeque};

use super::budget::{estimate_tokens, truncate_to_tokens};

const K1: f32 = 1.2;
const B: f32 = 0.75;
const DEFAULT_MAX_DOCS: usize = 256;
const DEFAULT_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Extra context lines kept before and after a matching line.
const SNIPPET_CONTEXT_LINES: usize = 1;

/// One recalled snippet and where it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct RecallHit {
    /// Stable key: an observation id (`obs-3`) for tool outputs, or an internal
    /// segment key (`seg-12`) for archived conversation segments.
    pub key: String,
    /// Model-readable provenance, e.g. `read_file 输出` or `历史对话 · 用户`.
    pub label: String,
    /// Extracted passage near the strongest query match.
    pub snippet: String,
    pub tokens: usize,
}

#[derive(Debug)]
struct IndexedDoc {
    key: String,
    label: String,
    text: String,
    terms: HashMap<String, u32>,
    length: usize,
    seq: u64,
}

/// Bounded in-memory lexical index for session recall.
#[derive(Debug)]
pub struct RecallIndex {
    docs: VecDeque<IndexedDoc>,
    bytes: usize,
    max_docs: usize,
    max_bytes: usize,
    next_seq: u64,
}

impl Default for RecallIndex {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_DOCS, DEFAULT_MAX_BYTES)
    }
}

impl RecallIndex {
    pub fn new(max_docs: usize, max_bytes: usize) -> Self {
        Self {
            docs: VecDeque::new(),
            bytes: 0,
            max_docs: max_docs.max(1),
            max_bytes: max_bytes.max(1024),
            next_seq: 0,
        }
    }

    /// Insert or replace a document with a stable `key`.
    pub fn put(
        &mut self,
        key: impl Into<String>,
        label: impl Into<String>,
        text: impl Into<String>,
    ) {
        let key = key.into();
        let label = label.into();
        let text = text.into();
        if text.trim().is_empty() {
            return;
        }
        if let Some(pos) = self.docs.iter().position(|doc| doc.key == key)
            && let Some(old) = self.docs.remove(pos)
        {
            self.bytes = self.bytes.saturating_sub(old.text.len());
        }
        let terms = term_frequencies(&tokenize(&text));
        let length = terms.values().map(|count| *count as usize).sum();
        let bytes = text.len();
        self.bytes = self.bytes.saturating_add(bytes);
        self.docs.push_back(IndexedDoc {
            key,
            label,
            text,
            terms,
            length,
            seq: self.next_seq,
        });
        self.next_seq += 1;
        self.enforce_limits();
    }

    pub fn len(&self) -> usize {
        self.docs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }

    fn enforce_limits(&mut self) {
        while self.docs.len() > self.max_docs
            || (self.bytes > self.max_bytes && self.docs.len() > 1)
        {
            if let Some(old) = self.docs.pop_front() {
                self.bytes = self.bytes.saturating_sub(old.text.len());
            } else {
                break;
            }
        }
    }

    /// Retrieve up to `max_items` documents most relevant to `query`, never
    /// exceeding `max_tokens` total for the snippets. `exclude` lists keys
    /// already present in the active working set so recall never duplicates
    /// text the model can already see.
    pub fn query(
        &self,
        query: &str,
        max_tokens: usize,
        max_items: usize,
        exclude: &[String],
    ) -> Vec<RecallHit> {
        self.query_thresholded(query, max_tokens, max_items, exclude, 0.0, 0.0)
    }

    /// Thresholded query used for automatic context injection: requires an
    /// absolute `min_score` and a relative score of at least `rel_floor` times
    /// the best hit's score, suppressing weak distractor matches that easily
    /// mislead small models.
    pub fn query_thresholded(
        &self,
        query: &str,
        max_tokens: usize,
        max_items: usize,
        exclude: &[String],
        min_score: f32,
        rel_floor: f32,
    ) -> Vec<RecallHit> {
        if self.docs.is_empty() || max_tokens == 0 || max_items == 0 {
            return Vec::new();
        }
        let mut query_terms = unique_terms(&tokenize(query))
            .into_iter()
            .filter(|term| !is_stop_term(term))
            .collect::<Vec<_>>();
        if query_terms.len() > 96 {
            query_terms.truncate(96);
        }
        if query_terms.is_empty() {
            return Vec::new();
        }

        let total = self.docs.len() as f32;
        let avg_len =
            (self.docs.iter().map(|doc| doc.length).sum::<usize>() as f32 / total).max(1.0);
        let mut document_freq: HashMap<&str, usize> = HashMap::new();
        for term in &query_terms {
            let df = self
                .docs
                .iter()
                .filter(|doc| doc.terms.contains_key(term.as_str()))
                .count();
            document_freq.insert(term.as_str(), df);
        }

        let mut scored: Vec<(f32, &IndexedDoc)> = Vec::new();
        for doc in &self.docs {
            if exclude.iter().any(|key| key == &doc.key) {
                continue;
            }
            let mut score = 0.0_f32;
            for term in &query_terms {
                let Some(&tf) = doc.terms.get(term.as_str()) else {
                    continue;
                };
                let df = document_freq.get(term.as_str()).copied().unwrap_or(0) as f32;
                let idf = (1.0 + (total - df + 0.5) / (df + 0.5)).ln();
                let tf = tf as f32;
                let norm =
                    tf * (K1 + 1.0) / (tf + K1 * (1.0 - B + B * doc.length as f32 / avg_len));
                score += idf * norm * term_weight(term);
            }
            if score > 0.0 {
                // Slight recency tie-breaker for equally relevant evidence.
                let recency = 1.0 + (doc.seq as f32 * 1e-5).min(0.05);
                scored.push((score * recency, doc));
            }
        }
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        let best = scored.first().map(|(score, _)| *score).unwrap_or(0.0);
        scored.retain(|(score, _)| *score >= min_score && *score >= best * rel_floor);

        let per_snippet_cap = (max_tokens / max_items.clamp(1, max_items)).max(48);
        let mut hits = Vec::new();
        let mut used = 0usize;
        for (_, doc) in scored {
            if hits.len() >= max_items || used >= max_tokens {
                break;
            }
            let allowance = max_tokens - used;
            let snippet = best_excerpt(&doc.text, &query_terms, per_snippet_cap.min(allowance));
            if snippet.is_empty() {
                continue;
            }
            let tokens = estimate_tokens(&snippet);
            used = used.saturating_add(tokens);
            hits.push(RecallHit {
                key: doc.key.clone(),
                label: doc.label.clone(),
                snippet,
                tokens,
            });
        }
        hits
    }
}

/// Split text into searchable terms: lowercase ASCII words (keeping compound
/// identifiers like `read_file` as well as their parts `read`, `file`, and
/// splitting camelCase words), CJK bigrams, and single characters for 1-char
/// CJK runs. CJK bigrams avoid dictionary dependencies on edge devices while
/// keeping Chinese queries precise.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut ascii_run = String::new();
    let mut cjk_run: Vec<char> = Vec::new();

    fn flush_ascii(run: &mut String, out: &mut Vec<String>) {
        if run.is_empty() {
            return;
        }
        let lower = run.to_ascii_lowercase();
        if lower.len() >= 2 || lower.chars().all(|c| c.is_ascii_digit()) {
            out.push(lower);
        }
        for part in split_identifier(run) {
            out.push(part);
        }
        run.clear();
    }

    fn flush_cjk(run: &mut Vec<char>, out: &mut Vec<String>) {
        if run.len() == 1 {
            out.push(run[0].to_string());
        } else {
            for pair in run.windows(2) {
                out.push(pair.iter().collect());
            }
        }
        run.clear();
    }

    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            flush_cjk(&mut cjk_run, &mut out);
            ascii_run.push(ch);
        } else if is_cjk_char(ch) {
            flush_ascii(&mut ascii_run, &mut out);
            cjk_run.push(ch);
        } else {
            flush_ascii(&mut ascii_run, &mut out);
            flush_cjk(&mut cjk_run, &mut out);
        }
    }
    flush_ascii(&mut ascii_run, &mut out);
    flush_cjk(&mut cjk_run, &mut out);
    out
}

fn split_identifier(original: &str) -> Vec<String> {
    // Split snake_case on `_` and camelCase on lowercase→uppercase transitions.
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut prev_lower = false;
    for ch in original.chars() {
        if ch == '_' {
            if !current.is_empty() {
                parts.push(std::mem::take(&mut current));
            }
            prev_lower = false;
            continue;
        }
        if ch.is_uppercase() && prev_lower && !current.is_empty() {
            parts.push(std::mem::take(&mut current));
        }
        prev_lower = ch.is_lowercase() || ch.is_ascii_digit();
        current.extend(ch.to_lowercase());
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
        .into_iter()
        .filter(|part| part.len() >= 2 || part.chars().all(|c| c.is_ascii_digit()))
        .collect()
}

fn unique_terms(tokens: &[String]) -> Vec<String> {
    let mut seen = Vec::new();
    for token in tokens {
        if !seen.iter().any(|existing| existing == token) {
            seen.push(token.clone());
        }
    }
    seen
}

fn term_frequencies(tokens: &[String]) -> HashMap<String, u32> {
    let mut map: HashMap<String, u32> = HashMap::new();
    for token in tokens {
        *map.entry(token.clone()).or_insert(0) += 1;
    }
    map
}

/// Pick the passage around the lines with the highest query-term density.
fn best_excerpt(text: &str, query_terms: &[String], max_tokens: usize) -> String {
    if max_tokens == 0 {
        return String::new();
    }
    if estimate_tokens(text) <= max_tokens {
        return text.to_owned();
    }

    let lines: Vec<&str> = text.lines().collect();
    let line_weights: Vec<f32> = lines
        .iter()
        .map(|line| line_score(line, query_terms))
        .collect();

    // Choose the anchor line with the highest density, breaking ties toward
    // later lines (conclusions are often at the end of tool outputs).
    let mut best_anchor = None;
    let mut best_score = 0.0_f32;
    for (idx, score) in line_weights.iter().copied().enumerate() {
        if score > best_score || (score == best_score && score > 0.0) {
            best_score = score;
            best_anchor = Some(idx);
        }
    }

    let raw = match best_anchor {
        Some(anchor) if lines.len() > 1 => {
            let start = anchor.saturating_sub(SNIPPET_CONTEXT_LINES);
            let end = (anchor + 1 + SNIPPET_CONTEXT_LINES).min(lines.len());
            let prefix = if start > 0 { "…\n" } else { "" };
            let suffix = if end < lines.len() { "\n…" } else { "" };
            format!("{prefix}{}{suffix}", lines[start..end].join("\n"))
        }
        _ => text.to_owned(),
    };

    if estimate_tokens(&raw) <= max_tokens {
        return raw;
    }
    truncate_to_tokens(&raw, max_tokens)
}

fn line_score(line: &str, query_terms: &[String]) -> f32 {
    let tokens = tokenize(line);
    if tokens.is_empty() {
        return 0.0;
    }
    let counts = term_frequencies(&tokens);
    let mut score = 0.0_f32;
    for term in query_terms {
        if let Some(&count) = counts.get(term.as_str()) {
            score += 1.0 + count.min(5) as f32 * 0.2;
        }
    }
    // Normalize slightly by line length so a one-word tiny line does not
    // always beat a rich passage that matches several distinct terms.
    let distinct = query_terms
        .iter()
        .filter(|term| counts.contains_key(term.as_str()))
        .count();
    score * (0.5 + 0.5 * distinct as f32)
}

/// Identifier-like terms (long ASCII words, numbers, snake_case identifiers)
/// carry far more retrieval certainty in a small session than a single generic
/// CJK bigram, so a single exact identifier hit can clear the auto-recall gate.
fn term_weight(term: &str) -> f32 {
    if term.is_ascii() && term.len() >= 4 {
        1.8
    } else {
        1.0
    }
}

/// Pure filler/function bigrams with almost no retrieval value in a tiny
/// session corpus (they match dozens of unrelated turns and drown real signal).
fn is_stop_term(term: &str) -> bool {
    matches!(
        term,
        "一个"
            | "我们"
            | "你们"
            | "他们"
            | "可以"
            | "什么"
            | "怎么"
            | "这个"
            | "那个"
            | "一下"
            | "帮我"
            | "请问"
            | "告诉"
            | "现在"
            | "就是"
            | "还是"
            | "有没有"
            | "the"
            | "and"
            | "for"
            | "you"
    )
}

fn is_cjk_char(ch: char) -> bool {
    matches!(ch as u32,
        0x2E80..=0x2EFF
        | 0x3000..=0x303F
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xAC00..=0xD7AF
        | 0xF900..=0xFAFF
        | 0x20000..=0x2FA1F
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizer_handles_cjk_bigrams_and_identifiers() {
        let tokens = tokenize("read_file 配置文件");
        assert!(tokens.contains(&"read_file".to_owned()));
        assert!(tokens.contains(&"read".to_owned()));
        assert!(tokens.contains(&"file".to_owned()));
        assert!(tokens.contains(&"配置".to_owned()));
        assert!(tokens.contains(&"置文".to_owned()));
        assert!(tokens.contains(&"文件".to_owned()));
    }

    #[test]
    fn recall_finds_matching_cjk_and_drills_to_relevant_lines() {
        let mut index = RecallIndex::default();
        let filler: Vec<String> = (1..=60)
            .map(|i| format!("无关的普通日志行 {i} 没有关键词"))
            .collect();
        let doc = format!(
            "{}\n第 61 行：数据库连接池上限是 max_pool_size = 37\n{}",
            filler[..30].join("\n"),
            filler[30..].join("\n")
        );
        index.put("obs-1", "read_file 输出", doc);

        let hits = index.query("连接池上限是多少", 200, 3, &[]);
        assert_eq!(hits.len(), 1);
        assert!(
            hits[0].snippet.contains("max_pool_size = 37"),
            "{}",
            hits[0].snippet
        );
        assert!(estimate_tokens(&hits[0].snippet) <= 200);

        // Already-visible keys are excluded.
        let none = index.query("连接池上限", 200, 3, &["obs-1".to_owned()]);
        assert!(none.is_empty());
    }

    #[test]
    fn recall_ranks_by_relevance_and_respects_token_budget() {
        let mut index = RecallIndex::default();
        index.put("seg-1", "历史对话", "用户喜欢喝绿茶，喜欢杭州龙井。");
        index.put(
            "seg-2",
            "历史对话",
            "服务器部署在内蒙古机房，使用 Kubernetes 集群。",
        );
        index.put("seg-3", "历史对话", "今天天气晴朗，适合出门散步。");

        let hits = index.query("Kubernetes 集群在哪里", 60, 5, &[]);
        assert!(!hits.is_empty());
        assert_eq!(hits[0].key, "seg-2");
        let total: usize = hits.iter().map(|hit| hit.tokens).sum();
        assert!(total <= 60, "tokens {total} > 60");
    }

    #[test]
    fn replacing_key_updates_without_duplicates_and_bounds_memory() {
        let mut index = RecallIndex::new(2, 10_000);
        index.put("k1", "a", "alpha one");
        index.put("k1", "a", "beta two");
        index.put("k2", "b", "gamma three");
        index.put("k3", "c", "delta four");
        assert_eq!(index.len(), 2);
        let hits = index.query("alpha", 100, 5, &[]);
        assert!(hits.is_empty(), "stale replaced text must be removed");
    }
}
