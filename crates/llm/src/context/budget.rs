//! Token estimation and the hard prompt budget.
//!
//! The estimator is deliberately conservative and tokenizer-independent: a
//! small model's context is the scarce resource, so over-estimating is safer
//! than overflowing mid-turn. CJK characters count as one token each, other
//! text as roughly four characters per token.

/// Rough token count of `text`.
pub fn estimate_tokens(text: &str) -> usize {
    let mut tokens = 0.0_f64;
    for ch in text.chars() {
        tokens += if is_cjk(ch) { 1.0 } else { 0.25 };
    }
    tokens.ceil() as usize
}

/// Rough token count of a message list, including per-message framing.
pub fn estimate_messages_tokens(messages: &[crate::provider::Message]) -> usize {
    messages
        .iter()
        .map(|message| estimate_tokens(&message.content).saturating_add(4))
        .sum()
}

/// Keep the longest prefix of `text` that fits `max_tokens`.
///
/// Returns an empty string for a zero budget and appends `…` when content was
/// dropped. The result is always a valid UTF-8 string.
pub fn truncate_to_tokens(text: &str, max_tokens: usize) -> String {
    if max_tokens == 0 {
        return String::new();
    }
    if estimate_tokens(text) <= max_tokens {
        return text.to_owned();
    }
    // Reserve room for the ellipsis so the result still respects the budget.
    let limit = max_tokens.saturating_sub(1) as f64;
    let mut used = 0.0_f64;
    let mut end = 0usize;
    for (index, ch) in text.char_indices() {
        let cost = if is_cjk(ch) { 1.0 } else { 0.25 };
        if used + cost > limit {
            break;
        }
        used += cost;
        end = index + ch.len_utf8();
    }
    let mut out = String::with_capacity(end + '…'.len_utf8());
    out.push_str(&text[..end]);
    if end < text.len() {
        out.push('…');
    }
    out
}

/// Whether `ch` belongs to a CJK block where one character is usually one
/// token for the tokenizers used by the supported models.
pub fn is_cjk(ch: char) -> bool {
    matches!(ch as u32,
        0x2E80..=0x2EFF     // CJK radicals
        | 0x3000..=0x303F   // CJK punctuation
        | 0x3040..=0x30FF   // Hiragana / Katakana
        | 0x3400..=0x4DBF   // CJK extension A
        | 0x4E00..=0x9FFF   // CJK unified
        | 0xAC00..=0xD7AF   // Hangul
        | 0xF900..=0xFAFF   // compatibility ideographs
        | 0xFF00..=0xFFEF   // half/full-width forms
        | 0x20000..=0x2FA1F // extensions B+
    )
}

/// Budget for one model call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextBudget {
    /// The model's full context window.
    pub window_tokens: usize,
    /// Space kept for the model's answer.
    pub reserve_output_tokens: usize,
    /// Slack for tokenizer drift and provider-side framing.
    pub safety_margin_tokens: usize,
}

impl ContextBudget {
    pub fn new(window_tokens: usize, reserve_output_tokens: usize) -> Self {
        let safety_margin_tokens = (window_tokens / 20).clamp(32, 512);
        Self {
            window_tokens,
            reserve_output_tokens,
            safety_margin_tokens,
        }
    }

    /// Tokens available to the prompt.
    pub fn prompt_tokens(&self) -> usize {
        self.window_tokens
            .saturating_sub(self.reserve_output_tokens)
            .saturating_sub(self.safety_margin_tokens)
    }
}

impl Default for ContextBudget {
    fn default() -> Self {
        // A phone-class model: 8k window, 1k answer, room for framing.
        Self::new(8192, 1024)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_is_estimated_conservatively() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("hello"), 2); // 5 chars / 4, rounded up
        assert_eq!(estimate_tokens("你好"), 2);
        assert_eq!(estimate_tokens("你好world"), 4);
    }

    #[test]
    fn truncation_respects_the_budget_and_utf8() {
        let text = "你好，世界！this is a longer English tail";
        for budget in 0..20 {
            let out = truncate_to_tokens(text, budget);
            assert!(estimate_tokens(&out) <= budget.max(1) || out.is_empty());
            assert!(std::str::from_utf8(out.as_bytes()).is_ok());
        }
        assert_eq!(truncate_to_tokens("short", 10), "short");
        assert!(truncate_to_tokens(text, 3).ends_with('…'));
    }

    #[test]
    fn prompt_budget_keeps_output_and_margin() {
        let budget = ContextBudget::new(8192, 1024);
        assert!(budget.prompt_tokens() < 8192 - 1024);
        assert!(budget.prompt_tokens() > 6000);
        assert_eq!(ContextBudget::new(100, 200).prompt_tokens(), 0);
    }
}
