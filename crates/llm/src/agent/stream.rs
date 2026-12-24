//! Incremental decoder for streaming agent envelopes.
//!
//! Tool-calling small models emit JSON envelopes such as
//! `{"action":"final","content":"..."}`. A chat UI wants the user-visible
//! `content` text token by token — never the JSON wrapper or tool arguments.
//! [`EnvelopeStreamDecoder`] buffers just enough prologue to tell final
//! answers apart from tool calls, then unescapes the `content` string
//! incrementally (including `\uXXXX` surrogate pairs split across chunks).

use super::tools::{Envelope, parse_envelope};

const MAX_DETECT_BYTES: usize = 2048;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
enum Mode {
    #[default]
    Detect,
    Plain,
    Silent,
    Final(FinalDecoder),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FinalDecoder {
    /// Byte offset in `raw` up to which content has been decoded.
    cursor: usize,
    done: bool,
    pending_high: Option<u16>,
}

/// Incrementally turns raw model output into user-visible text deltas.
#[derive(Debug, Default)]
pub struct EnvelopeStreamDecoder {
    raw: String,
    emitted: String,
    mode: Mode,
}

impl EnvelopeStreamDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one raw model text chunk and return text safe to display now.
    pub fn feed(&mut self, chunk: &str) -> String {
        self.raw.push_str(chunk);
        match &self.mode {
            Mode::Plain => {
                self.emitted.push_str(chunk);
                chunk.to_owned()
            }
            Mode::Silent => String::new(),
            Mode::Final(_) => self.drain_final(),
            Mode::Detect => {
                let mut out = self.try_detect();
                if matches!(self.mode, Mode::Final(_)) {
                    out.push_str(&self.drain_final());
                }
                out
            }
        }
    }

    /// After the provider stream ends, return any remaining visible text that
    /// was not emitted yet (guarantees the user never loses part of an answer).
    pub fn finish(&mut self) -> String {
        let mut tail = match &self.mode {
            Mode::Final(_) => self.drain_final(),
            Mode::Detect => {
                let mut out = self.try_detect();
                if matches!(self.mode, Mode::Final(_)) {
                    out.push_str(&self.drain_final());
                }
                out
            }
            Mode::Plain | Mode::Silent => String::new(),
        };
        match parse_envelope(&self.raw) {
            Some(Envelope::Final(content)) => {
                if let Some(rest) = content.strip_prefix(&self.emitted) {
                    if !rest.is_empty() {
                        tail.push_str(rest);
                        self.emitted.push_str(rest);
                    }
                } else if self.emitted.is_empty() {
                    tail.push_str(&content);
                    self.emitted.push_str(&content);
                }
            }
            _ if matches!(self.mode, Mode::Plain)
                && self.emitted.is_empty()
                && !self.raw.is_empty() =>
            {
                tail.push_str(&self.raw);
                self.emitted = self.raw.clone();
            }
            _ => {}
        }
        tail
    }

    fn switch_to_plain(&mut self) -> String {
        self.mode = Mode::Plain;
        if self.emitted.is_empty() && !self.raw.is_empty() {
            self.emitted = self.raw.clone();
            return self.raw.clone();
        }
        String::new()
    }

    /// Returns initial visible text when switching straight to `Plain`.
    fn try_detect(&mut self) -> String {
        if self.mode != Mode::Detect {
            return String::new();
        }
        let trimmed = self.raw.trim_start();
        let (body, body_offset) = if let Some(rest) = trimmed.strip_prefix("```") {
            if rest.is_empty() {
                return String::new(); // Incomplete fence opener.
            }
            let after_lang = if let Some(after) = rest.strip_prefix("json") {
                after
            } else if "json".starts_with(rest) {
                return String::new(); // Partial "json" language tag.
            } else if rest.starts_with('\n') || rest.starts_with('\r') {
                rest
            } else {
                return self.switch_to_plain();
            };
            let after_ws = after_lang.trim_start();
            if after_ws.is_empty() {
                return String::new(); // Waiting for `{` on the next line.
            }
            let offset = self.raw.len() - after_ws.len();
            (after_ws, offset)
        } else if trimmed.starts_with('`') {
            if "```".starts_with(trimmed) {
                return String::new(); // Partial backtick fence.
            }
            return self.switch_to_plain();
        } else {
            (trimmed, self.raw.len() - trimmed.len())
        };

        if !body.starts_with('{') {
            return self.switch_to_plain();
        }

        let scan = scan_top_level(&body[1..], body_offset + 1);
        if scan.has_name {
            self.mode = Mode::Silent;
            return String::new();
        }
        if let Some(action) = scan.action.as_deref()
            && action != "final"
            && !"final".starts_with(action)
        {
            self.mode = Mode::Silent;
            return String::new();
        }
        if let Some(content_pos) = scan.content_pos {
            self.mode = Mode::Final(FinalDecoder {
                cursor: content_pos,
                done: false,
                pending_high: None,
            });
            return String::new();
        }
        if self.raw.len() >= MAX_DETECT_BYTES {
            self.mode = Mode::Silent;
        }
        String::new()
    }

    fn drain_final(&mut self) -> String {
        let Mode::Final(state) = &mut self.mode else {
            return String::new();
        };
        let mut out = String::new();
        decode_into(&self.raw, state, &mut out);
        self.emitted.push_str(&out);
        out
    }
}

fn decode_into(raw: &str, state: &mut FinalDecoder, out: &mut String) {
    if state.done || state.cursor >= raw.len() {
        return;
    }
    let slice = &raw[state.cursor..];
    let mut chars = slice.chars().peekable();
    let mut consumed = 0usize;
    macro_rules! flush_high {
        () => {
            if state.pending_high.take().is_some() {
                out.push('\u{FFFD}');
            }
        };
    }
    while let Some(ch) = chars.next() {
        if ch == '"' {
            flush_high!();
            state.done = true;
            consumed += 1;
            break;
        }
        if ch != '\\' {
            flush_high!();
            out.push(ch);
            consumed += ch.len_utf8();
            continue;
        }
        let Some(&esc) = chars.peek() else {
            break; // Trailing backslash: wait for next chunk.
        };
        match esc {
            '"' | '\\' | '/' => {
                chars.next();
                flush_high!();
                out.push(esc);
                consumed += 2;
            }
            'n' | 't' | 'r' | 'b' | 'f' => {
                chars.next();
                flush_high!();
                out.push(match esc {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    'b' => '\u{8}',
                    _ => '\u{c}',
                });
                consumed += 2;
            }
            'u' => {
                let mut hex = [0u8; 4];
                let mut taken = 0;
                let mut clone = chars.clone();
                clone.next(); // skip 'u'
                while taken < 4 {
                    match clone.peek() {
                        Some(c) if c.is_ascii_hexdigit() => {
                            hex[taken] = *c as u8;
                            clone.next();
                            taken += 1;
                        }
                        _ => break,
                    }
                }
                if taken < 4 {
                    break; // Incomplete \uXXXX: wait for next chunk.
                }
                let hex_str = std::str::from_utf8(&hex).unwrap_or("0");
                let Ok(code) = u16::from_str_radix(hex_str, 16) else {
                    break;
                };
                for _ in 0..5 {
                    chars.next();
                }
                consumed += 6;
                if (0xD800..=0xDBFF).contains(&code) {
                    flush_high!();
                    state.pending_high = Some(code);
                } else if (0xDC00..=0xDFFF).contains(&code) {
                    if let Some(high) = state.pending_high.take() {
                        let scalar = 0x10000
                            + ((u32::from(high) - 0xD800) << 10)
                            + (u32::from(code) - 0xDC00);
                        out.push(char::from_u32(scalar).unwrap_or('\u{FFFD}'));
                    } else {
                        out.push('\u{FFFD}');
                    }
                } else {
                    flush_high!();
                    out.push(char::from_u32(u32::from(code)).unwrap_or('\u{FFFD}'));
                }
            }
            _ => {
                // Invalid escape: stop streaming cleanly; `parse_envelope`
                // fallback in `finish` handles malformed JSON.
                break;
            }
        }
    }
    state.cursor += consumed;
}

struct ScanResult {
    action: Option<String>,
    content_pos: Option<usize>,
    has_name: bool,
}

/// Minimal scanner over the inside of a top-level JSON object (`{` stripped).
/// Stops cleanly at any incomplete token without failing.
fn scan_top_level(mut input: &str, mut base: usize) -> ScanResult {
    let mut out = ScanResult {
        action: None,
        content_pos: None,
        has_name: false,
    };
    loop {
        input = input.trim_start();
        base += input.len() - input.trim_start().len();
        if input.is_empty() || input.starts_with('}') {
            return out;
        }
        if !input.starts_with('"') {
            return out;
        }
        let Some((key, key_consumed, _)) = read_json_string(input, base) else {
            return out;
        };
        input = &input[key_consumed..];
        base += key_consumed;
        input = input.trim_start();
        base += input.len() - input.trim_start().len();
        if !input.starts_with(':') {
            return out;
        }
        input = &input[1..];
        base += 1;
        input = input.trim_start();
        base += input.len() - input.trim_start().len();
        if input.is_empty() {
            return out;
        }
        if input.starts_with('"') {
            let pos_after_quote = base + 1;
            match read_json_string(input, base) {
                Some((value, consumed, closed)) => {
                    record_key(&mut out, &key, &value, pos_after_quote);
                    input = &input[consumed..];
                    base += consumed;
                    if !closed {
                        return out;
                    }
                    let next = input.trim_start();
                    base += input.len() - next.len();
                    input = next;
                    if let Some(rest) = input.strip_prefix(',') {
                        input = rest;
                        base += 1;
                        continue;
                    }
                    return out;
                }
                None => return out,
            }
        } else if input.starts_with('{') || input.starts_with('[') {
            // Nested object/array (`arguments`): skip balanced block.
            let skip = skip_balanced(input);
            base += skip;
            input = &input[skip..];
            let next = input.trim_start();
            base += input.len() - next.len();
            input = next;
            if let Some(rest) = input.strip_prefix(',') {
                input = rest;
                base += 1;
                continue;
            }
            return out;
        } else {
            // Scalar (number / bool / null): skip to `,` or `}`.
            let end = input.find([',', '}']).unwrap_or(input.len());
            base += end;
            input = &input[end..];
            if let Some(rest) = input.strip_prefix(',') {
                input = rest;
                base += 1;
                continue;
            }
            return out;
        }
    }
}

fn record_key(out: &mut ScanResult, key: &str, value: &str, value_pos: usize) {
    match key {
        "name" => out.has_name = true,
        "action" => out.action = Some(value.to_owned()),
        "content" if out.content_pos.is_none() => out.content_pos = Some(value_pos),
        _ => {}
    }
}

/// Read a leading JSON string literal (starting with `"`). Returns
/// `(unescaped_value, consumed_bytes, is_closed)`.
fn read_json_string(s: &str, _base: usize) -> Option<(String, usize, bool)> {
    let mut chars = s.chars();
    if chars.next()? != '"' {
        return None;
    }
    let mut consumed = 1usize;
    let mut out = String::new();
    while let Some(ch) = chars.next() {
        consumed += ch.len_utf8();
        match ch {
            '"' => return Some((out, consumed, true)),
            '\\' => {
                let esc = chars.next()?;
                consumed += esc.len_utf8();
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    'b' => out.push('\u{8}'),
                    'f' => out.push('\u{c}'),
                    'u' => {
                        let mut hex = String::new();
                        for _ in 0..4 {
                            let h = chars.next()?;
                            consumed += h.len_utf8();
                            hex.push(h);
                        }
                        if let Ok(code) = u16::from_str_radix(&hex, 16)
                            && let Some(c) = char::from_u32(u32::from(code))
                        {
                            out.push(c);
                        }
                    }
                    other => out.push(other),
                }
            }
            other => out.push(other),
        }
    }
    Some((out, consumed, false))
}

fn skip_balanced(s: &str) -> usize {
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escaped = false;
    for (i, ch) in s.char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' | '[' => depth += 1,
            '}' | ']' => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
    }
    s.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect_stream(raw: &str, step: usize) -> String {
        let mut decoder = EnvelopeStreamDecoder::new();
        let mut visible = String::new();
        let chars: Vec<(usize, char)> = raw.char_indices().collect();
        let mut idx = 0;
        while idx < chars.len() {
            let start = chars[idx].0;
            let end_idx = (idx + step).min(chars.len());
            let end = if end_idx < chars.len() {
                chars[end_idx].0
            } else {
                raw.len()
            };
            visible.push_str(&decoder.feed(&raw[start..end]));
            idx = end_idx;
        }
        visible.push_str(&decoder.finish());
        visible
    }

    #[test]
    fn final_envelope_decodes_identically_at_every_split_point() {
        let content =
            "第一行：端口 5492\n含引号 \"quoted\"、换行\t制表与 emoji 🚀🎉 以及斜杠 \\ 结束";
        let raw = format!(
            "{{\"action\":\"final\",\"content\":\"{}\"}}",
            content
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n")
                .replace('\t', "\\t")
        );
        for step in 1..=raw.chars().count() {
            assert_eq!(collect_stream(&raw, step), content, "step={step}");
        }
        // Two arbitrary split points across unicode escapes.
        for a in 1..raw.len().min(40) {
            if !raw.is_char_boundary(a) {
                continue;
            }
            for b in (a + 1)..raw.len().min(60) {
                if !raw.is_char_boundary(b) {
                    continue;
                }
                let mut d = EnvelopeStreamDecoder::new();
                let mut got = d.feed(&raw[..a]);
                got.push_str(&d.feed(&raw[a..b]));
                got.push_str(&d.feed(&raw[b..]));
                got.push_str(&d.finish());
                assert_eq!(got, content, "cuts at {a}, {b}");
            }
        }
    }

    #[test]
    fn unicode_escape_sequences_are_unescaped_across_chunks() {
        let raw = r#"{"action":"final","content":"emoji \uD83D\uDE00 温度 \u4e2d\u56fd"}"#;
        for step in 1..=12 {
            assert_eq!(
                collect_stream(raw, step),
                "emoji 😀 温度 中国",
                "step={step}"
            );
        }
    }

    #[test]
    fn tool_calls_never_stream_json_to_user() {
        let raw = r#"{"action":"tool","name":"read_file","arguments":{"path":"notes.txt"}}"#;
        for step in 1..=raw.chars().count() {
            assert_eq!(collect_stream(raw, step), "", "tool leaked at step={step}");
        }
    }

    #[test]
    fn plain_text_and_code_fences_and_reordered_keys() {
        assert_eq!(
            collect_stream("直接回答：端口是 8080。", 1),
            "直接回答：端口是 8080。"
        );
        let fenced = "```json\n{\"action\":\"final\",\"content\":\"围栏回答\"}\n```";
        assert_eq!(collect_stream(fenced, 2), "围栏回答");
        let reordered = r#"{"content":"先写 content 也可以","action":"final"}"#;
        assert_eq!(collect_stream(reordered, 3), "先写 content 也可以");
        let tool_no_action = r#"{"name":"list_dir","arguments":{"path":"."}}"#;
        assert_eq!(collect_stream(tool_no_action, 2), "");
    }
}
