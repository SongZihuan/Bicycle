//! Incremental parser for the router's local tool-calling JSON envelope.
//!
//! Unlike `parse_envelope` (which needs the full reply), this state machine
//! decodes tokens as they arrive from the worker so `/v1` streaming handlers
//! can forward text deltas and tool-call argument deltas in real time.
//!
//! Grammar-constrained replies have fixed key order (`action`, then `final`'s
//! `content` or `tool`'s `name`/`calls` → `arguments`), which makes exact
//! incremental parsing small and deterministic. Non-envelope text (unconstrained
//! engines or scripted mocks) falls back to raw text pass-through.

#[derive(Debug, Clone, PartialEq)]
pub enum EnvelopeStreamEvent {
    /// Decoded assistant text (already JSON-unescaped).
    TextDelta(String),
    /// A new tool call started at `index` (0-based).
    ToolStart { index: u32, name: String },
    /// Incremental raw JSON fragment for `tool_calls[index].function.arguments`.
    ToolArgsDelta { index: u32, delta: String },
    /// Tool call `index` finished emitting arguments.
    ToolEnd { index: u32 },
}

#[derive(Debug, Clone)]
enum Phase {
    Detect,
    RootKey,
    ActionColon,
    ActionValue,
    FinalComma,
    FinalContentKey,
    FinalContentColon,
    FinalOpenQuote,
    FinalText,
    ToolComma,
    ToolKey,
    SingleNameColon,
    SingleNameValue,
    SingleArgsComma,
    SingleArgsKey,
    SingleArgsColon,
    MultiArrayColon,
    MultiArrayOpen,
    MultiItemOpen { index: u32 },
    MultiNameKey { index: u32 },
    MultiNameColon { index: u32 },
    MultiNameValue { index: u32 },
    MultiArgsComma { index: u32 },
    MultiArgsKey { index: u32 },
    MultiArgsColon { index: u32 },
    ArgsValue { index: u32, multi: bool },
    CloseArgsObject { multi: bool, next_index: u32 },
    MultiSeparator { index: u32 },
    Tail,
    Raw,
}

#[derive(Debug, Clone)]
struct ValScan {
    started: bool,
    container: bool,
    scalar_str: bool,
    depth: i32,
    in_str: bool,
    esc: bool,
}

impl ValScan {
    fn new() -> Self {
        Self {
            started: false,
            container: false,
            scalar_str: false,
            depth: 0,
            in_str: false,
            esc: false,
        }
    }
}

fn utf8_len(first: u8) -> usize {
    match first {
        0x00..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        _ => 4,
    }
}

fn complete_utf8_prefix(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.len(),
        Err(err) => err.valid_up_to(),
    }
}

/// Scan a complete JSON string literal starting at `bytes[0] == b'"'`.
/// Returns `(end_byte_index_after_quote, decoded)` if complete.
fn full_json_string(bytes: &[u8]) -> Option<(usize, String)> {
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut i = 1;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                let decoded = serde_json::from_slice(&bytes[..=i]).ok()?;
                return Some((i + 1, decoded));
            }
            b'\\' => {
                if i + 1 >= bytes.len() {
                    return None;
                }
                i += if bytes[i + 1] == b'u' { 6 } else { 2 };
            }
            _ => i += 1,
        }
    }
    None
}

/// Scan a JSON string body starting right after its opening quote.
/// Returns `(bytes_consumed_including_closing_quote_if_closed, closed, decoded_prefix)`.
fn string_body_prefix(bytes: &[u8]) -> (usize, bool, String) {
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                let decoded = decode_fragment(&bytes[..i]);
                return (i + 1, true, decoded);
            }
            b'\\' => {
                if i + 1 >= bytes.len() {
                    break;
                }
                let esc = bytes[i + 1];
                if esc == b'u' {
                    if i + 6 > bytes.len() {
                        break;
                    }
                    let hex = &bytes[i + 2..i + 6];
                    if !hex.iter().all(|b| b.is_ascii_hexdigit()) {
                        break;
                    }
                    let code = u16::from_str_radix(std::str::from_utf8(hex).unwrap_or("0"), 16)
                        .unwrap_or(0);
                    if (0xD800..=0xDBFF).contains(&code) {
                        // High surrogate needs the following \uXXXX low surrogate.
                        if i + 12 > bytes.len()
                            || &bytes[i + 6..i + 8] != b"\\u"
                            || !bytes[i + 8..i + 12].iter().all(|b| b.is_ascii_hexdigit())
                        {
                            break;
                        }
                        i += 12;
                    } else {
                        i += 6;
                    }
                } else {
                    i += 2;
                }
            }
            _ => {
                let len = utf8_len(bytes[i]);
                if i + len > bytes.len() {
                    break;
                }
                i += len;
            }
        }
    }
    let decoded = decode_fragment(&bytes[..i]);
    (i, false, decoded)
}

fn decode_fragment(fragment: &[u8]) -> String {
    if fragment.is_empty() {
        return String::new();
    }
    let mut quoted = Vec::with_capacity(fragment.len() + 2);
    quoted.push(b'"');
    quoted.extend_from_slice(fragment);
    quoted.push(b'"');
    serde_json::from_slice(&quoted).unwrap_or_default()
}

/// Streaming parser for one local tool-enabled generation.
pub struct ToolEnvelopeStream {
    buf: Vec<u8>,
    pos: usize,
    phase: Phase,
    scan: ValScan,
    started_any_tool: bool,
    emitted_anything: bool,
}

impl Default for ToolEnvelopeStream {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolEnvelopeStream {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            pos: 0,
            phase: Phase::Detect,
            scan: ValScan::new(),
            started_any_tool: false,
            emitted_anything: false,
        }
    }

    pub fn has_tool_calls(&self) -> bool {
        self.started_any_tool
    }

    pub fn push(&mut self, chunk: &str) -> Vec<EnvelopeStreamEvent> {
        self.buf.extend_from_slice(chunk.as_bytes());
        self.pump(false)
    }

    /// Flush any safely decodable remainder when the worker stream ends.
    pub fn finish(&mut self) -> Vec<EnvelopeStreamEvent> {
        let mut out = self.pump(true);
        match self.phase {
            Phase::Raw => {
                if self.pos < self.buf.len() {
                    let slice = &self.buf[self.pos..];
                    let end = complete_utf8_prefix(slice);
                    if end > 0 {
                        out.push(EnvelopeStreamEvent::TextDelta(
                            String::from_utf8_lossy(&slice[..end]).into_owned(),
                        ));
                        self.pos += end;
                    }
                    // Emit whatever remains (including trailing partial UTF-8 bytes
                    // that never completed) as lossy text so nothing is dropped.
                    if self.pos < self.buf.len() {
                        let s = String::from_utf8_lossy(&self.buf[self.pos..]).into_owned();
                        if !s.is_empty() {
                            out.push(EnvelopeStreamEvent::TextDelta(s));
                        }
                    }
                }
            }
            Phase::FinalText => {
                let (_, _, decoded) = string_body_prefix(&self.buf[self.pos..]);
                if !decoded.is_empty() {
                    out.push(EnvelopeStreamEvent::TextDelta(decoded));
                }
            }
            _ => {}
        }
        self.pos = self.buf.len();
        out
    }

    fn remaining(&self) -> &[u8] {
        &self.buf[self.pos..]
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.remaining().first() {
            if b.is_ascii_whitespace() {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn take_byte(&mut self, want: u8) -> Option<bool> {
        let rem = self.remaining();
        let Some(&first) = rem.first() else {
            return None; // need more tokens
        };
        if first != want {
            return Some(false); // mismatch
        }
        self.pos += 1;
        Some(true)
    }

    fn pump(&mut self, eof: bool) -> Vec<EnvelopeStreamEvent> {
        let mut events = Vec::new();
        loop {
            let prev_pos = self.pos;
            let prev_disc = std::mem::discriminant(&self.phase);
            match &self.phase {
                Phase::Detect => {
                    self.skip_ws();
                    let Some(&b) = self.remaining().first() else {
                        break;
                    };
                    if b != b'{' {
                        self.phase = Phase::Raw;
                        continue;
                    }
                    self.pos += 1;
                    self.phase = Phase::RootKey;
                }
                Phase::RootKey => {
                    self.skip_ws();
                    let Some((used, key)) = full_json_string(self.remaining()) else {
                        if eof && self.pos == 1 && !self.emitted_anything {
                            // Unterminated non-string JSON: raw fallback.
                            self.pos = 0;
                            self.phase = Phase::Raw;
                            continue;
                        }
                        break;
                    };
                    if key != "action" {
                        self.pos = 0;
                        self.phase = Phase::Raw;
                        continue;
                    }
                    self.pos += used;
                    self.phase = Phase::ActionColon;
                }
                Phase::ActionColon => {
                    self.skip_ws();
                    match self.take_byte(b':') {
                        Some(true) => self.phase = Phase::ActionValue,
                        _ => break,
                    }
                }
                Phase::ActionValue => {
                    self.skip_ws();
                    let Some((used, action)) = full_json_string(self.remaining()) else {
                        break;
                    };
                    self.pos += used;
                    self.phase = match action.as_str() {
                        "final" => Phase::FinalComma,
                        "tool" => Phase::ToolComma,
                        _ => {
                            self.pos = 0;
                            Phase::Raw
                        }
                    };
                }
                Phase::FinalComma => {
                    self.skip_ws();
                    match self.take_byte(b',') {
                        Some(true) => {
                            self.skip_ws();
                            self.phase = Phase::FinalContentKey;
                        }
                        _ => break,
                    }
                }
                Phase::FinalContentKey => {
                    self.skip_ws();
                    let Some((used, key)) = full_json_string(self.remaining()) else {
                        break;
                    };
                    if key != "content" {
                        break;
                    }
                    self.pos += used;
                    self.phase = Phase::FinalContentColon;
                }
                Phase::FinalContentColon => {
                    self.skip_ws();
                    match self.take_byte(b':') {
                        Some(true) => {
                            self.skip_ws();
                            self.phase = Phase::FinalOpenQuote;
                        }
                        _ => break,
                    }
                }
                Phase::FinalOpenQuote => match self.take_byte(b'"') {
                    Some(true) => self.phase = Phase::FinalText,
                    _ => break,
                },
                Phase::FinalText => {
                    let (used, closed, decoded) = string_body_prefix(self.remaining());
                    self.pos += used;
                    if !decoded.is_empty() {
                        self.emitted_anything = true;
                        events.push(EnvelopeStreamEvent::TextDelta(decoded));
                    }
                    if closed {
                        self.phase = Phase::Tail;
                    } else {
                        break;
                    }
                }
                Phase::Tail => {
                    self.pos = self.buf.len();
                    break;
                }
                Phase::Raw => {
                    let end = if eof {
                        self.remaining().len()
                    } else {
                        complete_utf8_prefix(self.remaining())
                    };
                    if end > 0 {
                        let text = String::from_utf8_lossy(&self.buf[self.pos..self.pos + end])
                            .into_owned();
                        self.pos += end;
                        self.emitted_anything = true;
                        events.push(EnvelopeStreamEvent::TextDelta(text));
                    }
                    break;
                }
                Phase::ToolComma => {
                    self.skip_ws();
                    match self.take_byte(b',') {
                        Some(true) => {
                            self.skip_ws();
                            self.phase = Phase::ToolKey;
                        }
                        _ => break,
                    }
                }
                Phase::ToolKey => {
                    self.skip_ws();
                    let Some((used, key)) = full_json_string(self.remaining()) else {
                        break;
                    };
                    self.pos += used;
                    match key.as_str() {
                        "name" => self.phase = Phase::SingleNameColon,
                        "calls" => self.phase = Phase::MultiArrayColon,
                        _ => break,
                    }
                }
                Phase::SingleNameColon => {
                    self.skip_ws();
                    match self.take_byte(b':') {
                        Some(true) => {
                            self.skip_ws();
                            self.phase = Phase::SingleNameValue;
                        }
                        _ => break,
                    }
                }
                Phase::SingleNameValue => {
                    let Some((used, name)) = full_json_string(self.remaining()) else {
                        break;
                    };
                    self.pos += used;
                    self.started_any_tool = true;
                    self.emitted_anything = true;
                    events.push(EnvelopeStreamEvent::ToolStart { index: 0, name });
                    self.phase = Phase::SingleArgsComma;
                }
                Phase::SingleArgsComma => {
                    self.skip_ws();
                    match self.take_byte(b',') {
                        Some(true) => {
                            self.skip_ws();
                            self.phase = Phase::SingleArgsKey;
                        }
                        _ => break,
                    }
                }
                Phase::SingleArgsKey => {
                    self.skip_ws();
                    let Some((used, key)) = full_json_string(self.remaining()) else {
                        break;
                    };
                    if key != "arguments" {
                        break;
                    }
                    self.pos += used;
                    self.phase = Phase::SingleArgsColon;
                }
                Phase::SingleArgsColon => {
                    self.skip_ws();
                    match self.take_byte(b':') {
                        Some(true) => {
                            self.skip_ws();
                            self.scan = ValScan::new();
                            self.phase = Phase::ArgsValue {
                                index: 0,
                                multi: false,
                            };
                        }
                        _ => break,
                    }
                }
                Phase::MultiArrayColon => {
                    self.skip_ws();
                    match self.take_byte(b':') {
                        Some(true) => {
                            self.skip_ws();
                            self.phase = Phase::MultiArrayOpen;
                        }
                        _ => break,
                    }
                }
                Phase::MultiArrayOpen => {
                    self.skip_ws();
                    match self.take_byte(b'[') {
                        Some(true) => self.phase = Phase::MultiItemOpen { index: 0 },
                        _ => break,
                    }
                }
                Phase::MultiItemOpen { index } => {
                    let index = *index;
                    self.skip_ws();
                    let Some(&b) = self.remaining().first() else {
                        break;
                    };
                    if b == b']' {
                        self.pos += 1;
                        self.phase = Phase::Tail;
                        continue;
                    }
                    if b != b'{' {
                        break;
                    }
                    self.pos += 1;
                    self.phase = Phase::MultiNameKey { index };
                }
                Phase::MultiNameKey { index } => {
                    let index = *index;
                    self.skip_ws();
                    let Some((used, key)) = full_json_string(self.remaining()) else {
                        break;
                    };
                    if key != "name" {
                        break;
                    }
                    self.pos += used;
                    self.phase = Phase::MultiNameColon { index };
                }
                Phase::MultiNameColon { index } => {
                    let index = *index;
                    self.skip_ws();
                    match self.take_byte(b':') {
                        Some(true) => {
                            self.skip_ws();
                            self.phase = Phase::MultiNameValue { index };
                        }
                        _ => break,
                    }
                }
                Phase::MultiNameValue { index } => {
                    let index = *index;
                    let Some((used, name)) = full_json_string(self.remaining()) else {
                        break;
                    };
                    self.pos += used;
                    self.started_any_tool = true;
                    self.emitted_anything = true;
                    events.push(EnvelopeStreamEvent::ToolStart { index, name });
                    self.phase = Phase::MultiArgsComma { index };
                }
                Phase::MultiArgsComma { index } => {
                    let index = *index;
                    self.skip_ws();
                    match self.take_byte(b',') {
                        Some(true) => {
                            self.phase = Phase::MultiArgsKey { index };
                        }
                        _ => break,
                    }
                }
                Phase::MultiArgsKey { index } => {
                    let index = *index;
                    self.skip_ws();
                    let Some((used, key)) = full_json_string(self.remaining()) else {
                        break;
                    };
                    if key != "arguments" {
                        break;
                    }
                    self.pos += used;
                    self.phase = Phase::MultiArgsColon { index };
                }
                Phase::MultiArgsColon { index } => {
                    let index = *index;
                    self.skip_ws();
                    match self.take_byte(b':') {
                        Some(true) => {
                            self.skip_ws();
                            self.scan = ValScan::new();
                            self.phase = Phase::ArgsValue { index, multi: true };
                        }
                        _ => break,
                    }
                }
                Phase::ArgsValue { index, multi } => {
                    let (index, multi) = (*index, *multi);
                    let (scan, buf, pos) = (&mut self.scan, &self.buf, self.pos);
                    let (consumed, complete) = scan_value(scan, &buf[pos..]);
                    self.pos += consumed;
                    if consumed > 0 {
                        let text =
                            String::from_utf8(self.buf[self.pos - consumed..self.pos].to_vec())
                                .unwrap_or_default();
                        if !text.is_empty() {
                            events.push(EnvelopeStreamEvent::ToolArgsDelta { index, delta: text });
                        }
                    }
                    if complete {
                        events.push(EnvelopeStreamEvent::ToolEnd { index });
                        self.phase = Phase::CloseArgsObject {
                            multi,
                            next_index: index + 1,
                        };
                    } else {
                        break;
                    }
                }
                Phase::CloseArgsObject { multi, next_index } => {
                    let (multi, next_index) = (*multi, *next_index);
                    self.skip_ws();
                    match self.take_byte(b'}') {
                        Some(true) => {
                            self.phase = if multi {
                                Phase::MultiSeparator { index: next_index }
                            } else {
                                Phase::Tail
                            };
                        }
                        _ => break,
                    }
                }
                Phase::MultiSeparator { index } => {
                    let index = *index;
                    self.skip_ws();
                    let Some(&b) = self.remaining().first() else {
                        break;
                    };
                    if b == b',' {
                        self.pos += 1;
                        self.phase = Phase::MultiItemOpen { index };
                    } else if b == b']' {
                        self.pos += 1;
                        self.phase = Phase::Tail;
                    } else {
                        break;
                    }
                }
            }
            if self.pos == prev_pos && prev_disc == std::mem::discriminant(&self.phase) {
                break;
            }
        }
        events
    }
}

/// Scan a JSON value for incremental `arguments` streaming. Returns
/// `(consumed_bytes, complete)`; every byte counted in `self.scan`'s state is
/// within `consumed_bytes`.
fn scan_value(scan: &mut ValScan, bytes: &[u8]) -> (usize, bool) {
    // Only scan complete UTF-8 sequences so bytes emitted are valid UTF-8.
    let valid_len = complete_utf8_prefix(bytes);
    let bytes = &bytes[..valid_len];
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if !scan.started {
            if b.is_ascii_whitespace() {
                i += 1;
                continue;
            }
            scan.started = true;
            scan.container = matches!(b, b'{' | b'[');
            if scan.container {
                scan.depth = 1;
            } else if b == b'"' {
                scan.in_str = true;
                scan.scalar_str = true;
            }
            i += 1;
            continue;
        }

        if scan.in_str {
            if scan.esc {
                scan.esc = false;
            } else if b == b'\\' {
                scan.esc = true;
            } else if b == b'"' {
                scan.in_str = false;
                if scan.scalar_str {
                    return (i + 1, true);
                }
            }
            i += 1;
            continue;
        }

        if !scan.container {
            // Primitive literal: end is marked by enclosing delimiter (left
            // unconsumed) or whitespace. Emit nothing partial until delimiter
            // is present — we track literal byte count in `depth` offset.
            if b == b',' || b == b'}' || b == b']' || b.is_ascii_whitespace() {
                return (i, true);
            }
            i += 1;
            continue;
        }

        match b {
            b'"' => scan.in_str = true,
            b'{' | b'[' => scan.depth += 1,
            b'}' | b']' => {
                scan.depth -= 1;
                if scan.depth == 0 {
                    return (i + 1, true);
                }
            }
            _ => {}
        }
        i += 1;
    }

    if !scan.container && scan.started {
        // Unfinished primitive at end of current buffer: only emit bytes up to
        // where we have already advanced state? State advanced `i` bytes; for
        // primitives numbers/true/false/null have no sub-state other than
        // `started`, so emitting `i` bytes and resuming scan at delimiter later
        // is consistent — EXCEPT we must not re-scan those `i` bytes. Since
        // caller advances `pos` by `i`, state and position stay aligned.
        return (i, false);
    }
    (i, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run_chunks(full: &str, chunk_size: usize) -> Vec<EnvelopeStreamEvent> {
        let mut stream = ToolEnvelopeStream::new();
        let mut out = Vec::new();
        // Split into groups of `chunk_size` chars (always char-boundary safe).
        let chars: Vec<char> = full.chars().collect();
        for group in chars.chunks(chunk_size.max(1)) {
            let piece: String = group.iter().collect();
            out.extend(stream.push(&piece));
        }
        out.extend(stream.finish());
        out
    }

    #[test]
    fn final_text_with_escapes_and_unicode_streams_exact() {
        let expected = "你好 \"world\"\nline2 \u{1F600} tail";
        let envelope = serde_json::to_string(&json!({
            "action": "final",
            "content": expected,
        }))
        .unwrap();
        for size in [1, 2, 3, 5, 17, 1000] {
            let events = run_chunks(&envelope, size);
            let text: String = events
                .into_iter()
                .filter_map(|e| match e {
                    EnvelopeStreamEvent::TextDelta(t) => Some(t),
                    _ => None,
                })
                .collect();
            assert_eq!(text, expected, "chunk size {size}");
        }
    }

    #[test]
    fn multi_tool_arguments_stream_and_concatenate_validly() {
        let envelope = r#"{"action":"tool","calls":[{"name":"search","arguments":{"q":"a\"b","tags":[1,2,{"x":"}"}]}},{"name":"get_weather","arguments":{"city":"巴黎","days":3}}]}"#;
        for size in [1, 2, 4, 9, 50, 1000] {
            let mut names = Vec::new();
            let mut args: std::collections::BTreeMap<u32, String> = Default::default();
            let mut starts = 0;
            let mut ends = 0;
            for ev in run_chunks(envelope, size) {
                match ev {
                    EnvelopeStreamEvent::ToolStart { index, name } => {
                        starts += 1;
                        assert_eq!(index as usize, names.len());
                        names.push(name);
                    }
                    EnvelopeStreamEvent::ToolArgsDelta { index, delta } => {
                        args.entry(index).or_default().push_str(&delta);
                    }
                    EnvelopeStreamEvent::ToolEnd { index } => {
                        assert_eq!(index as usize, ends);
                        ends += 1;
                    }
                    EnvelopeStreamEvent::TextDelta(t) => panic!("unexpected text {t:?}"),
                }
            }
            assert_eq!(starts, 2, "size {size}");
            assert_eq!(ends, 2, "size {size}");
            assert_eq!(names, vec!["search", "get_weather"]);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&args[&0]).unwrap(),
                json!({"q": "a\"b", "tags": [1, 2, {"x": "}"}]})
            );
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&args[&1]).unwrap(),
                json!({"city": "巴黎", "days": 3})
            );
        }
    }

    #[test]
    fn legacy_single_tool_and_primitive_args_supported() {
        let envelope = r#"{"action":"tool","name":"calc","arguments":{"expr":"1+2","n":10}}"#;
        let mut stream = ToolEnvelopeStream::new();
        let mut out = Vec::new();
        for b in envelope.as_bytes() {
            let s = (*b as char).to_string();
            out.extend(stream.push(&s));
        }
        out.extend(stream.finish());
        assert!(stream.has_tool_calls());
        let args: String = out
            .iter()
            .filter_map(|e| match e {
                EnvelopeStreamEvent::ToolArgsDelta { delta, .. } => Some(delta.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&args).unwrap(),
            json!({"expr": "1+2", "n": 10})
        );

        let prim = r#"{"action":"tool","name":"f","arguments":42}"#;
        let mut s = ToolEnvelopeStream::new();
        let mut args = String::new();
        for part in [&prim.as_bytes()[..10], &prim.as_bytes()[10..]] {
            let text = std::str::from_utf8(part).unwrap();
            for ev in s.push(text) {
                if let EnvelopeStreamEvent::ToolArgsDelta { delta, .. } = ev {
                    args.push_str(&delta);
                }
            }
        }
        for ev in s.finish() {
            if let EnvelopeStreamEvent::ToolArgsDelta { delta, .. } = ev {
                args.push_str(&delta);
            }
        }
        assert_eq!(args, "42");
    }

    #[test]
    fn plain_non_json_text_falls_back_to_raw_streaming() {
        let text = "直接回答，没有信封 {\"partial\": 1";
        let events = run_chunks(text, 3);
        let joined: String = events
            .into_iter()
            .filter_map(|e| match e {
                EnvelopeStreamEvent::TextDelta(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(joined, text);
    }
}
