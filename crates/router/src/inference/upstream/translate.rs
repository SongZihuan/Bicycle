//! Pure protocol translation between OpenAI Chat Completions, Anthropic Messages
//! and OpenAI Responses. Used when the client's API surface and the selected
//! upstream's native protocol differ.
//!
//! Nothing here performs I/O: HTTP and SSE framing live in the parent module, so
//! every conversion and state machine is unit-tested offline.

use std::collections::BTreeMap;

use bicycle_protocol::{
    anthropic as anthropic_wire,
    openai::{self, FinishReason as OpenAiFinish, FunctionType},
    responses as responses_wire,
};
use serde_json::{Value, json};

use crate::inference::tools;

/// One decoded SSE frame (`data` joined over multi-line `data:` fields).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    pub event: Option<String>,
    pub data: String,
}

impl SseFrame {
    pub fn data_only(data: impl Into<String>) -> Self {
        Self {
            event: None,
            data: data.into(),
        }
    }

    fn named(event: &str, value: &Value) -> Self {
        Self {
            event: Some(event.to_owned()),
            data: value.to_string(),
        }
    }
}

/// Incremental byte-level SSE decoder: handles frames split across network
/// chunks, UTF-8 multi-byte boundaries, `\r\n` endings and comment heartbeats.
#[derive(Debug, Default)]
pub struct SseParser {
    buffer: Vec<u8>,
}

impl SseParser {
    /// Feed raw bytes and return all complete frames.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<SseFrame> {
        self.buffer.extend_from_slice(chunk);
        self.drain_complete(false)
    }

    /// Flush any trailing complete block at end of stream.
    pub fn flush(&mut self) -> Vec<SseFrame> {
        self.drain_complete(true)
    }

    fn drain_complete(&mut self, eof: bool) -> Vec<SseFrame> {
        let mut frames = Vec::new();
        let mut data_lines: Vec<String> = Vec::new();
        let mut event_name: Option<String> = None;
        // Only drain past complete events (terminated by a blank line); partial
        // event bytes stay in the buffer so `event:`/`data:` lines split across
        // TCP chunks are not separated or emitted prematurely.
        let mut committed = 0usize;
        let mut line_start = 0usize;

        while let Some(nl) = self.buffer[line_start..].iter().position(|b| *b == b'\n') {
            let line_end = line_start + nl;
            let raw_line = &self.buffer[line_start..line_end];
            let line = String::from_utf8_lossy(raw_line);
            let line = line.strip_suffix('\r').unwrap_or(&line);
            line_start = line_end + 1;
            Self::consume_line(line, &mut data_lines, &mut event_name, &mut frames);
            if line.is_empty() {
                committed = line_start;
            }
        }

        if eof {
            // Process any trailing line that ended at EOF without a final newline.
            if line_start < self.buffer.len() {
                let line = String::from_utf8_lossy(&self.buffer[line_start..]).into_owned();
                let line = line.strip_suffix('\r').unwrap_or(&line);
                Self::consume_line(line, &mut data_lines, &mut event_name, &mut frames);
            }
            if !data_lines.is_empty() {
                frames.push(SseFrame {
                    event: event_name.take(),
                    data: data_lines.join("\n"),
                });
            }
            self.buffer.clear();
            return frames;
        }

        self.buffer.drain(..committed);
        frames
    }

    fn consume_line(
        line: &str,
        data_lines: &mut Vec<String>,
        event_name: &mut Option<String>,
        frames: &mut Vec<SseFrame>,
    ) {
        if line.is_empty() {
            if !data_lines.is_empty() {
                frames.push(SseFrame {
                    event: event_name.take(),
                    data: std::mem::take(data_lines).join("\n"),
                });
            }
            *event_name = None;
        } else if line.starts_with(':') {
            // Comment / keep-alive line: ignore.
        } else if let Some(data) = line.strip_prefix("data:") {
            data_lines.push(data.strip_prefix(' ').unwrap_or(data).to_owned());
        } else if let Some(name) = line.strip_prefix("event:") {
            *event_name = Some(name.strip_prefix(' ').unwrap_or(name).trim().to_owned());
        }
    }
}

// ============================================================================
// Request conversions
// ============================================================================

fn content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| match part {
                Value::String(text) => Some(text.as_str()),
                Value::Object(_) => part.get("text").and_then(Value::as_str),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Anthropic `tool_use.input` must be a JSON object even when prior OpenAI tool
/// arguments were malformed JSON, a bare string, or `null`.
fn tool_input_object(value: Option<&Value>) -> Value {
    match value {
        Some(Value::Object(_)) => value.cloned().unwrap_or_else(|| json!({})),
        Some(Value::String(raw)) => serde_json::from_str::<Value>(raw)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({})),
        _ => json!({}),
    }
}

fn openai_tools_to_anthropic(tools_value: &Value) -> Result<Vec<Value>, String> {
    let entries = tools_value
        .as_array()
        .ok_or_else(|| "`tools` must be an array".to_owned())?;
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let function = entry.get("function").unwrap_or(entry);
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
            .ok_or_else(|| "tool is missing `name`".to_owned())?;
        let mut tool = json!({
            "name": name,
            "description": function.get("description").and_then(Value::as_str).unwrap_or(""),
            "input_schema": function.get("parameters").cloned().unwrap_or_else(|| json!({ "type": "object" })),
        });
        if tool["description"] == Value::String(String::new()) {
            tool.as_object_mut()
                .expect("json! macro builds an object")
                .remove("description");
        }
        out.push(tool);
    }
    Ok(out)
}

fn anthropic_tools_to_openai(tools_value: &Value) -> Result<Vec<Value>, String> {
    let entries = tools_value
        .as_array()
        .ok_or_else(|| "`tools` must be an array".to_owned())?;
    entries
        .iter()
        .map(|entry| {
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())
                .ok_or_else(|| "tool is missing `name`".to_owned())?;
            Ok(json!({
                "type": "function",
                "function": {
                    "name": name,
                    "description": entry.get("description").and_then(Value::as_str).unwrap_or(""),
                    "parameters": entry.get("input_schema").cloned().unwrap_or_else(|| json!({ "type": "object" })),
                }
            }))
        })
        .collect()
}

fn openai_tool_choice_to_anthropic(choice: &Value) -> Option<Value> {
    match choice {
        Value::String(kind) => match kind.as_str() {
            "auto" => Some(json!({ "type": "auto" })),
            "none" => Some(json!({ "type": "none" })),
            "required" => Some(json!({ "type": "any" })),
            _ => None,
        },
        Value::Object(map) => {
            let name = map
                .get("function")
                .and_then(|f| f.get("name"))
                .or_else(|| map.get("name"))
                .and_then(Value::as_str)?;
            Some(json!({ "type": "tool", "name": name }))
        }
        _ => None,
    }
}

fn anthropic_tool_choice_to_openai(choice: &Value) -> Option<Value> {
    match choice {
        Value::String(kind) => match kind.as_str() {
            "auto" => Some(Value::String("auto".into())),
            "none" => Some(Value::String("none".into())),
            "any" | "required" => Some(Value::String("required".into())),
            _ => None,
        },
        Value::Object(map) => match map.get("type").and_then(Value::as_str) {
            Some("auto") => Some(Value::String("auto".into())),
            Some("none") => Some(Value::String("none".into())),
            Some("any") => Some(Value::String("required".into())),
            Some("tool") => {
                let name = map.get("name").and_then(Value::as_str)?;
                Some(json!({ "type": "function", "function": { "name": name } }))
            }
            _ => None,
        },
        _ => None,
    }
}

/// OpenAI `/v1/chat/completions` body → Anthropic `/v1/messages` body.
pub fn chat_to_anthropic(
    body: &Value,
    upstream_model: &str,
    default_max_tokens: u32,
) -> Result<Value, String> {
    let mut system_parts: Vec<String> = Vec::new();
    let mut messages: Vec<Value> = Vec::new();

    for msg in body
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| "`messages` is required".to_owned())?
    {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
        match role {
            "system" | "developer" => {
                let text = content_text(msg.get("content").unwrap_or(&Value::Null));
                if !text.is_empty() {
                    system_parts.push(text);
                }
            }
            "tool" => {
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": msg.get("tool_call_id").and_then(Value::as_str).unwrap_or(""),
                    "content": content_text(msg.get("content").unwrap_or(&Value::Null)),
                });
                // Consecutive tool messages share one Anthropic `user` turn.
                if let Some(last) = messages.last_mut()
                    && last.get("role").and_then(Value::as_str) == Some("user")
                    && last.get("content").is_some_and(|c| c.is_array())
                    && last["content"]
                        .as_array()
                        .is_some_and(|blocks| blocks.iter().all(|b| b["type"] == "tool_result"))
                {
                    last["content"]
                        .as_array_mut()
                        .expect("checked array above")
                        .push(block);
                } else {
                    messages.push(json!({ "role": "user", "content": [block] }));
                }
            }
            "assistant" => {
                let mut blocks = Vec::new();
                let text = content_text(msg.get("content").unwrap_or(&Value::Null));
                if !text.is_empty() {
                    blocks.push(json!({ "type": "text", "text": text }));
                }
                if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
                    for call in calls {
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": call.get("id").and_then(Value::as_str).unwrap_or(""),
                            "name": call.pointer("/function/name").and_then(Value::as_str).unwrap_or(""),
                            "input": tool_input_object(call.pointer("/function/arguments")),
                        }));
                    }
                }
                if !blocks.is_empty() {
                    messages.push(json!({ "role": "assistant", "content": blocks }));
                }
            }
            _ => {
                let text = content_text(msg.get("content").unwrap_or(&Value::Null));
                messages.push(json!({
                    "role": "user",
                    "content": [{ "type": "text", "text": text }],
                }));
            }
        }
    }

    if messages.is_empty() {
        return Err("request must contain at least one non-system message".to_owned());
    }

    let max_tokens = body
        .get("max_completion_tokens")
        .or_else(|| body.get("max_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(u64::from(default_max_tokens))
        .max(1);
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);

    let mut out = json!({
        "model": upstream_model,
        "max_tokens": max_tokens,
        "messages": messages,
        "stream": stream,
    });
    let map = out.as_object_mut().expect("json! macro builds an object");
    if !system_parts.is_empty() {
        map.insert("system".into(), Value::String(system_parts.join("\n\n")));
    }
    for key in ["temperature", "top_p", "top_k"] {
        if let Some(value) = body.get(key).filter(|v| !v.is_null()) {
            map.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(stop) = body.get("stop").filter(|v| !v.is_null()) {
        let seqs = match stop {
            Value::String(text) => vec![Value::String(text.clone())],
            Value::Array(items) => items
                .iter()
                .filter_map(|v| v.as_str().map(|s| Value::String(s.to_owned())))
                .collect(),
            _ => Vec::new(),
        };
        if !seqs.is_empty() {
            map.insert("stop_sequences".into(), Value::Array(seqs));
        }
    }

    let tool_choice = body
        .get("tool_choice")
        .and_then(openai_tool_choice_to_anthropic);
    let is_none_choice = tool_choice
        .as_ref()
        .is_some_and(|c| c.get("type").and_then(Value::as_str) == Some("none"));
    if !is_none_choice && let Some(tools_value) = body.get("tools").filter(|v| !v.is_null()) {
        let tools = openai_tools_to_anthropic(tools_value)?;
        if !tools.is_empty() {
            map.insert("tools".into(), Value::Array(tools));
            if let Some(choice) = tool_choice {
                map.insert("tool_choice".into(), choice);
            }
        }
    }
    Ok(out)
}

/// Anthropic `/v1/messages` body → OpenAI `/v1/chat/completions` body.
pub fn anthropic_to_chat(body: &Value, upstream_model: &str) -> Result<Value, String> {
    let mut messages: Vec<Value> = Vec::new();
    if let Some(system) = body.get("system").filter(|v| !v.is_null()) {
        let text = content_text(system);
        if !text.is_empty() {
            messages.push(json!({ "role": "system", "content": text }));
        }
    }
    for msg in body
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| "`messages` is required".to_owned())?
    {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
        let Some(content) = msg.get("content") else {
            continue;
        };
        if content.is_string() {
            messages.push(json!({ "role": role, "content": content_text(content) }));
            continue;
        }
        let Some(blocks) = content.as_array() else {
            continue;
        };
        if role == "assistant" {
            let text = blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n");
            let tool_calls: Vec<Value> = blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
                .map(|b| {
                    let input = b.get("input").cloned().unwrap_or_else(|| json!({}));
                    json!({
                        "id": b.get("id").and_then(Value::as_str).unwrap_or(""),
                        "type": "function",
                        "function": {
                            "name": b.get("name").and_then(Value::as_str).unwrap_or(""),
                            "arguments": input.to_string(),
                        }
                    })
                })
                .collect();
            if !text.is_empty() || !tool_calls.is_empty() {
                messages.push(json!({
                    "role": "assistant",
                    "content": if text.is_empty() { Value::Null } else { Value::String(text) },
                    "tool_calls": if tool_calls.is_empty() { Value::Null } else { Value::Array(tool_calls) },
                }));
            }
        } else {
            // Tool results first so OpenAI sees them immediately after the
            // assistant `tool_calls` message; then plain user text.
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": block.get("tool_use_id").and_then(Value::as_str).unwrap_or(""),
                        "content": tool_result_text(block.get("content").unwrap_or(&Value::Null)),
                    }));
                }
            }
            let text = blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) != Some("tool_result"))
                .map(|b| match b.get("text") {
                    Some(Value::String(t)) => t.clone(),
                    _ => String::new(),
                })
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            if !text.is_empty() {
                messages.push(json!({ "role": "user", "content": text }));
            }
        }
    }

    if messages.is_empty() {
        return Err("request must contain at least one message".to_owned());
    }

    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let mut out = json!({
        "model": upstream_model,
        "max_tokens": body.get("max_tokens").and_then(Value::as_u64).unwrap_or(4096).max(1),
        "messages": messages,
        "stream": stream,
    });
    let map = out.as_object_mut().expect("json! macro builds an object");
    if stream {
        map.insert("stream_options".into(), json!({ "include_usage": true }));
    }
    // OpenAI chat completions reject Anthropic's `top_k`.
    for key in ["temperature", "top_p"] {
        if let Some(value) = body.get(key).filter(|v| !v.is_null()) {
            map.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(seqs) = body.get("stop_sequences").and_then(Value::as_array)
        && !seqs.is_empty()
    {
        map.insert("stop".into(), Value::Array(seqs.clone()));
    }

    let choice = body
        .get("tool_choice")
        .and_then(anthropic_tool_choice_to_openai);
    let none_choice = choice.as_ref().is_some_and(|c| c.as_str() == Some("none"));
    if !none_choice && let Some(tools_value) = body.get("tools").filter(|v| !v.is_null()) {
        let tools = anthropic_tools_to_openai(tools_value)?;
        if !tools.is_empty() {
            map.insert("tools".into(), Value::Array(tools));
            if let Some(choice) = choice {
                map.insert("tool_choice".into(), choice);
            }
        }
    }
    Ok(out)
}

/// Responses `input` items → native OpenAI chat messages, keeping tool history as
/// `assistant.tool_calls` + `role: "tool"` linked by `call_id` so `chat_to_anthropic`
/// can also translate them into `tool_use` / `tool_result` blocks.
fn responses_chat_messages(
    input: &bicycle_protocol::responses::InputParam,
) -> Result<Vec<Value>, String> {
    if let bicycle_protocol::responses::InputParam::Text(text) = input {
        return Ok(vec![json!({ "role": "user", "content": text })]);
    }
    let items = serde_json::to_value(input).map_err(|err| err.to_string())?;
    let mut messages: Vec<Value> = Vec::new();
    let mut pending_calls: Vec<Value> = Vec::new();

    fn flush_calls(messages: &mut Vec<Value>, pending: &mut Vec<Value>) {
        if !pending.is_empty() {
            let calls = std::mem::take(pending);
            messages.push(json!({
                "role": "assistant",
                "content": Value::Null,
                "tool_calls": calls,
            }));
        }
    }

    for item in items.as_array().into_iter().flatten() {
        let kind = item
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("message");
        match kind {
            "function_call" => {
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| "`function_call` item is missing `name`".to_owned())?;
                let call_id = item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .or_else(|| item.get("id").and_then(Value::as_str))
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        format!("call_{}", bicycle_protocol::session::new_request_id())
                    });
                let arguments = match item.get("arguments") {
                    Some(Value::String(raw)) if !raw.is_empty() => raw.clone(),
                    Some(Value::String(_)) | None | Some(Value::Null) => "{}".to_owned(),
                    Some(other) => other.to_string(),
                };
                pending_calls.push(json!({
                    "id": call_id,
                    "type": "function",
                    "function": { "name": name, "arguments": arguments },
                }));
            }
            "function_call_output" => {
                flush_calls(&mut messages, &mut pending_calls);
                let call_id = item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .or_else(|| item.get("id").and_then(Value::as_str))
                    .unwrap_or("");
                let content = match item.get("output") {
                    None | Some(Value::Null) => String::new(),
                    Some(value) => tool_result_text(value),
                };
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": content,
                }));
            }
            "message" => {
                flush_calls(&mut messages, &mut pending_calls);
                let role = match item.get("role").and_then(Value::as_str) {
                    Some("system" | "developer") => "system",
                    Some("assistant") => "assistant",
                    _ => "user",
                };
                let content = content_text(item.get("content").unwrap_or(&Value::Null));
                messages.push(json!({ "role": role, "content": content }));
            }
            other => return Err(format!("Input items of type {other:?} are not supported.")),
        }
    }
    flush_calls(&mut messages, &mut pending_calls);
    Ok(messages)
}

fn tool_result_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(_) => content_text(value),
        other => other.to_string(),
    }
}

/// Responses request → OpenAI chat completion body for an upstream.
pub fn responses_to_chat(
    req: &responses_wire::CreateResponse,
    upstream_model: &str,
    default_max_tokens: u32,
) -> Result<Value, String> {
    let mut messages: Vec<Value> = Vec::new();
    if let Some(instructions) = &req.instructions
        && !instructions.is_empty()
    {
        messages.push(json!({ "role": "system", "content": instructions }));
    }
    messages.extend(responses_chat_messages(&req.input)?);
    if messages.is_empty() {
        return Err("`input` is required and must not be empty".to_owned());
    }

    let stream = req.stream.unwrap_or(false);
    let mut out = json!({
        "model": upstream_model,
        "messages": messages,
        "max_tokens": req.max_output_tokens.unwrap_or(default_max_tokens).max(1),
        "stream": stream,
    });
    let map = out.as_object_mut().expect("json! macro builds an object");
    for (src, dst) in [
        ("temperature", req.temperature.map(|v| json!(v))),
        ("top_p", req.top_p.map(|v| json!(v))),
    ] {
        if let Some(value) = dst.filter(|v| !v.is_null()) {
            map.insert(src.to_owned(), value);
        }
    }
    if stream {
        map.insert("stream_options".into(), json!({ "include_usage": true }));
    }

    let choice_value = req
        .tool_choice
        .as_ref()
        .and_then(|c| serde_json::to_value(c).ok());
    let choice = tools::normalize_responses_tool_choice(choice_value.as_ref());
    let none_choice = choice.as_ref().is_some_and(|c| c.as_str() == Some("none"));
    let tools_value = req
        .tools
        .as_ref()
        .and_then(|tools| serde_json::to_value(tools).ok());
    if !none_choice && let Some(tools_value) = &tools_value {
        // Normalize Responses flat tools to nested chat tool objects.
        let specs_tools: Vec<Value> = tools_value
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| {
                if entry.get("function").is_some() {
                    entry.clone()
                } else {
                    json!({
                        "type": "function",
                        "function": {
                            "name": entry.get("name").cloned().unwrap_or(Value::Null),
                            "description": entry.get("description").cloned().unwrap_or(Value::Null),
                            "parameters": entry.get("parameters").cloned().unwrap_or(Value::Null),
                        }
                    })
                }
            })
            .collect();
        if !specs_tools.is_empty() {
            map.insert("tools".into(), Value::Array(specs_tools));
            if let Some(choice) = choice {
                map.insert("tool_choice".into(), choice);
            }
        }
    }

    if let Some(text) = &req.text {
        let format = match &text.format {
            responses_wire::TextResponseFormatConfiguration::Text => None,
            responses_wire::TextResponseFormatConfiguration::JsonObject => {
                Some(json!({ "type": "json_object" }))
            }
            responses_wire::TextResponseFormatConfiguration::JsonSchema(schema) => Some(json!({
                "type": "json_schema",
                "json_schema": {
                    "name": schema.name,
                    "schema": schema.schema,
                    "strict": schema.strict,
                }
            })),
        };
        if let Some(format) = format {
            map.insert("response_format".into(), format);
        }
    }
    Ok(out)
}

// ============================================================================
// Non-streaming response conversions
// ============================================================================

fn finish_to_anthropic(reason: Option<&str>) -> anthropic_wire::StopReason {
    match reason {
        Some("length") => anthropic_wire::StopReason::MaxTokens,
        Some("tool_calls" | "function_call") => anthropic_wire::StopReason::ToolUse,
        _ => anthropic_wire::StopReason::EndTurn,
    }
}

fn anthropic_finish_to_openai(reason: Option<&str>) -> OpenAiFinish {
    match reason {
        Some("max_tokens") => OpenAiFinish::Length,
        Some("tool_use") => OpenAiFinish::ToolCalls,
        _ => OpenAiFinish::Stop,
    }
}

/// OpenAI chat completion JSON → Anthropic Messages response JSON.
pub fn chat_to_anthropic_message(chat: &Value, public_model: &str) -> Result<Value, String> {
    let choice = chat
        .pointer("/choices/0")
        .ok_or_else(|| "upstream chat response has no choices".to_owned())?;
    let message = &choice["message"];
    let id_raw = chat.get("id").and_then(Value::as_str).unwrap_or("");
    let id = format!("msg_{}", id_raw.strip_prefix("chatcmpl-").unwrap_or(id_raw));
    let mut content: Vec<Value> = Vec::new();
    if let Some(text) = message.get("content").and_then(Value::as_str)
        && !text.is_empty()
    {
        content.push(json!({ "type": "text", "text": text }));
    }
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            let name = call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let args = tool_input_object(call.pointer("/function/arguments"));
            let call_id = call
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    format!("toolu_{}", bicycle_protocol::session::new_request_id())
                });
            content.push(json!({
                "type": "tool_use",
                "id": call_id,
                "name": name,
                "input": args,
            }));
        }
    }
    let stop_reason = finish_to_anthropic(choice.get("finish_reason").and_then(Value::as_str));
    let prompt_tokens = chat
        .pointer("/usage/prompt_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let completion_tokens = chat
        .pointer("/usage/completion_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let model = chat
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
        .unwrap_or(public_model);
    Ok(json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason.as_str(),
        "stop_sequence": null,
        "usage": {
            "input_tokens": prompt_tokens,
            "output_tokens": completion_tokens,
        },
    }))
}

/// Anthropic `input_tokens` excludes cache read/creation tokens; sum all three
/// for OpenAI `prompt_tokens` accounting.
fn anthropic_input_tokens(usage: &Value) -> u64 {
    [
        "input_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
    ]
    .iter()
    .filter_map(|key| usage.get(key).and_then(Value::as_u64))
    .sum()
}

/// Anthropic Messages response JSON → OpenAI chat completion JSON.
pub fn anthropic_to_chat_message(
    msg: &Value,
    public_model: &str,
    created: u64,
) -> Result<Value, String> {
    let blocks = msg
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| "upstream message response has no content blocks".to_owned())?;
    let mut texts = Vec::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    texts.push(text.to_owned());
                }
            }
            Some("tool_use") => {
                let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                let id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        format!("call_{}", bicycle_protocol::session::new_request_id())
                    });
                tool_calls.push(json!({
                    "id": id,
                    "type": "function",
                    "function": {
                        "name": block.get("name").and_then(Value::as_str).unwrap_or(""),
                        "arguments": input.to_string(),
                    }
                }));
            }
            _ => {}
        }
    }
    let content = if texts.is_empty() {
        Value::Null
    } else {
        Value::String(texts.join("\n"))
    };
    let tool_calls = if tool_calls.is_empty() {
        Value::Null
    } else {
        Value::Array(tool_calls)
    };
    let reason = anthropic_finish_to_openai(msg.get("stop_reason").and_then(Value::as_str));
    let prompt_tokens = msg.get("usage").map(anthropic_input_tokens).unwrap_or(0);
    let completion_tokens = msg
        .pointer("/usage/output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let id_raw = msg.get("id").and_then(Value::as_str).unwrap_or("");
    let id = format!("chatcmpl-{}", id_raw.strip_prefix("msg_").unwrap_or(id_raw));
    Ok(json!({
        "id": id,
        "object": "chat.completion",
        "created": created,
        "model": public_model,
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": content,
                "refusal": null,
                "tool_calls": tool_calls,
            },
            "finish_reason": openai::finish_reason_name(reason),
            "logprobs": null,
        }],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens + completion_tokens,
        },
    }))
}

/// OpenAI chat completion JSON → typed Responses API resource.
pub fn chat_to_response(
    chat: &Value,
    response_id: &str,
    public_model: &str,
) -> Result<responses_wire::Response, String> {
    let choice = chat
        .pointer("/choices/0")
        .ok_or_else(|| "upstream chat response has no choices".to_owned())?;
    let message = &choice["message"];
    let finish = choice.get("finish_reason").and_then(Value::as_str);
    let mut output = Vec::new();
    if let Some(text) = message.get("content").and_then(Value::as_str)
        && !text.is_empty()
    {
        let msg_id = format!("msg_{}", response_id.trim_start_matches("resp_"));
        output.push(responses_wire::output_message(
            &msg_id,
            responses_wire::OutputStatus::Completed,
            vec![responses_wire::output_message_part(text)],
        ));
    }
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            let item_id = format!("fc_{}", bicycle_protocol::session::new_request_id());
            let call_id = call
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("call_{}", bicycle_protocol::session::new_request_id()));
            let arguments = call
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            output.push(responses_wire::output_function_call(
                &item_id,
                &call_id,
                call.pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                arguments,
                responses_wire::OutputStatus::Completed,
            ));
        }
    }

    let status = if finish == Some("length") {
        responses_wire::ResponseStatus::Incomplete
    } else {
        responses_wire::ResponseStatus::Completed
    };
    let created_at = chat
        .get("created")
        .and_then(Value::as_u64)
        .unwrap_or_else(bicycle_protocol::time::now_unix);
    let mut response = responses_wire::new_response(response_id, public_model, created_at, status);
    if finish == Some("length") {
        response.incomplete_details = Some(responses_wire::IncompleteDetails {
            reason: "max_output_tokens".into(),
        });
    }
    if let Some(usage) = chat.get("usage").filter(|u| !u.is_null()) {
        response.usage = Some(responses_wire::response_usage(
            usage
                .get("prompt_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32,
            usage
                .get("completion_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32,
        ));
    }
    response.output = output;
    Ok(response)
}

// ============================================================================
// Incremental SSE converters
// ============================================================================

/// Synchronous state machine consuming upstream SSE frames and emitting frames
/// in the client's wire protocol.
pub trait SseConverter {
    fn push(&mut self, frame: SseFrame) -> Vec<SseFrame>;
    fn finish(&mut self) -> Vec<SseFrame>;
    /// Upstream failed mid-stream: emit a protocol error without synthesizing
    /// a normal completion (`finish_reason: stop` / `response.completed`).
    fn fail(&mut self, message: &str) -> Vec<SseFrame>;
}

/// Compose two converters (e.g. Anthropic SSE → Chat SSE → Responses SSE).
pub struct ChainConverter<A, B> {
    pub first: A,
    pub second: B,
}

impl<A: SseConverter, B: SseConverter> SseConverter for ChainConverter<A, B> {
    fn push(&mut self, frame: SseFrame) -> Vec<SseFrame> {
        let mut out = Vec::new();
        for intermediate in self.first.push(frame) {
            out.extend(self.second.push(intermediate));
        }
        out
    }

    fn finish(&mut self) -> Vec<SseFrame> {
        let mut out = Vec::new();
        for intermediate in self.first.finish() {
            out.extend(self.second.push(intermediate));
        }
        out.extend(self.second.finish());
        out
    }

    fn fail(&mut self, message: &str) -> Vec<SseFrame> {
        let mut out = Vec::new();
        for intermediate in self.first.fail(message) {
            out.extend(self.second.push(intermediate));
        }
        out.extend(self.second.fail(message));
        out
    }
}

fn chunk_json(chunk: &openai::ChatCompletionChunk) -> SseFrame {
    SseFrame::data_only(
        serde_json::to_string(chunk).expect("ChatCompletionChunk always serializes"),
    )
}

fn tool_delta_chunk(
    id: &str,
    model: &str,
    created: u64,
    index: u32,
    call_id: Option<String>,
    name: Option<String>,
    arguments: Option<String>,
) -> openai::ChatCompletionChunk {
    let mut chunk = openai::chat_chunk(id, model, created);
    chunk.choices.push(openai::ChunkChoice {
        index: 0,
        delta: openai::Delta {
            tool_calls: Some(vec![openai::ChatCompletionMessageToolCallChunk {
                index,
                id: call_id,
                r#type: Some(FunctionType::Function),
                function: Some(openai::FunctionCallStream {
                    name,
                    arguments: arguments.or_else(|| Some(String::new())),
                }),
            }]),
            ..Default::default()
        },
        finish_reason: None,
        logprobs: None,
    });
    chunk
}

/// Anthropic `/v1/messages` SSE → OpenAI chat completion SSE chunks.
pub struct AnthropicToChatStream {
    public_model: String,
    id: String,
    created: u64,
    include_usage: bool,
    input_tokens: u32,
    cached_input_tokens: u32,
    output_tokens: u32,
    tool_indices: BTreeMap<i64, u32>,
    next_tool_index: u32,
    pending_finish: Option<OpenAiFinish>,
    started: bool,
    done: bool,
}

impl AnthropicToChatStream {
    pub fn new(public_model: impl Into<String>, include_usage: bool) -> Self {
        Self {
            public_model: public_model.into(),
            id: format!("chatcmpl-{}", bicycle_protocol::session::new_request_id()),
            created: bicycle_protocol::time::now_unix(),
            include_usage,
            input_tokens: 0,
            cached_input_tokens: 0,
            output_tokens: 0,
            tool_indices: BTreeMap::new(),
            next_tool_index: 0,
            pending_finish: None,
            started: false,
            done: false,
        }
    }

    fn ensure_start(&mut self, out: &mut Vec<SseFrame>) {
        if !self.started {
            self.started = true;
            out.push(chunk_json(&openai::role_chunk(
                &self.id,
                &self.public_model,
                self.created,
            )));
        }
    }

    fn finish_all(&mut self) -> Vec<SseFrame> {
        if self.done {
            return Vec::new();
        }
        self.done = true;
        let mut out = Vec::new();
        self.ensure_start(&mut out);
        out.push(chunk_json(&openai::finish_chunk(
            &self.id,
            &self.public_model,
            self.created,
            self.pending_finish.unwrap_or(OpenAiFinish::Stop),
        )));
        if self.include_usage {
            out.push(chunk_json(&openai::usage_chunk(
                &self.id,
                &self.public_model,
                self.created,
                openai::usage(self.input_tokens, self.output_tokens),
            )));
        }
        out.push(SseFrame::data_only(openai::SSE_DONE));
        out
    }
}

impl SseConverter for AnthropicToChatStream {
    fn push(&mut self, frame: SseFrame) -> Vec<SseFrame> {
        if self.done || frame.data == openai::SSE_DONE {
            return Vec::new();
        }
        let Ok(value) = serde_json::from_str::<Value>(&frame.data) else {
            return Vec::new();
        };
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
        let mut out = Vec::new();
        match kind {
            "message_start" => {
                if let Some(usage) = value.pointer("/message/usage") {
                    self.input_tokens = anthropic_input_tokens(usage) as u32;
                    self.cached_input_tokens = usage
                        .get("cache_read_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        .saturating_add(
                            usage
                                .get("cache_creation_input_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                        ) as u32;
                }
                if let Some(output) = value
                    .pointer("/message/usage/output_tokens")
                    .and_then(Value::as_u64)
                {
                    self.output_tokens = output as u32;
                }
                if let Some(id) = value.pointer("/message/id").and_then(Value::as_str) {
                    self.id = format!("chatcmpl-{}", id.strip_prefix("msg_").unwrap_or(id));
                }
                self.ensure_start(&mut out);
            }
            "content_block_start" => {
                self.ensure_start(&mut out);
                if value.pointer("/content_block/type").and_then(Value::as_str) == Some("tool_use")
                {
                    let block_idx = value.get("index").and_then(Value::as_i64).unwrap_or(0);
                    let tool_idx = self.next_tool_index;
                    self.next_tool_index += 1;
                    self.tool_indices.insert(block_idx, tool_idx);
                    let block = &value["content_block"];
                    let call_id = block
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            format!("call_{}", bicycle_protocol::session::new_request_id())
                        });
                    let name = block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    out.push(chunk_json(&tool_delta_chunk(
                        &self.id,
                        &self.public_model,
                        self.created,
                        tool_idx,
                        Some(call_id),
                        Some(name),
                        Some(String::new()),
                    )));
                } else if let Some(text) = value
                    .pointer("/content_block/text")
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                {
                    out.push(chunk_json(&openai::content_chunk(
                        &self.id,
                        &self.public_model,
                        self.created,
                        text,
                    )));
                }
            }
            "content_block_delta" => {
                self.ensure_start(&mut out);
                match value.pointer("/delta/type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        if let Some(text) = value
                            .pointer("/delta/text")
                            .and_then(Value::as_str)
                            .filter(|t| !t.is_empty())
                        {
                            out.push(chunk_json(&openai::content_chunk(
                                &self.id,
                                &self.public_model,
                                self.created,
                                text,
                            )));
                        }
                    }
                    Some("input_json_delta") => {
                        let block_idx = value.get("index").and_then(Value::as_i64).unwrap_or(0);
                        let tool_idx = self.tool_indices.get(&block_idx).copied().unwrap_or(0);
                        if let Some(partial) =
                            value.pointer("/delta/partial_json").and_then(Value::as_str)
                        {
                            out.push(chunk_json(&tool_delta_chunk(
                                &self.id,
                                &self.public_model,
                                self.created,
                                tool_idx,
                                None,
                                None,
                                Some(partial.to_owned()),
                            )));
                        }
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(stop) = value.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.pending_finish = Some(anthropic_finish_to_openai(Some(stop)));
                }
                if let Some(tokens) = value
                    .pointer("/usage/output_tokens")
                    .and_then(Value::as_u64)
                {
                    self.output_tokens = tokens as u32;
                }
                if let Some(tokens) = value.pointer("/usage/input_tokens").and_then(Value::as_u64) {
                    self.input_tokens = (tokens as u32).saturating_add(self.cached_input_tokens);
                }
            }
            "message_stop" => out.extend(self.finish_all()),
            "error" => {
                if self.done {
                    return Vec::new();
                }
                self.done = true;
                let error = value.get("error").cloned().unwrap_or(value.clone());
                out.push(SseFrame::data_only(json!({ "error": error }).to_string()));
                out.push(SseFrame::data_only(openai::SSE_DONE));
            }
            _ => {}
        }
        out
    }

    fn finish(&mut self) -> Vec<SseFrame> {
        self.finish_all()
    }

    fn fail(&mut self, message: &str) -> Vec<SseFrame> {
        if self.done {
            return Vec::new();
        }
        self.done = true;
        vec![
            SseFrame::data_only(
                json!({ "error": { "message": message, "type": "server_error" } }).to_string(),
            ),
            SseFrame::data_only(openai::SSE_DONE),
        ]
    }
}

#[derive(Debug)]
struct PendingToolArgs {
    id: Option<String>,
    name: String,
    arguments: String,
}

/// OpenAI chat completion SSE → Anthropic Messages SSE.
///
/// Anthropic forbids deltas on closed content blocks, while OpenAI streams can
/// interleave parallel tool-call fragments arbitrarily. Tool arguments are
/// buffered per OpenAI `index` and flushed as contiguous Anthropic blocks (start
/// → full `input_json_delta` → stop) on finish; text still streams live.
pub struct ChatToAnthropicStream {
    public_model: String,
    id: String,
    started: bool,
    input_tokens: i64,
    output_tokens: i64,
    open_text_block: Option<i64>,
    next_block_index: i64,
    tool_order: Vec<u32>,
    tools: BTreeMap<u32, PendingToolArgs>,
    pending_stop: Option<anthropic_wire::StopReason>,
    done: bool,
}

impl ChatToAnthropicStream {
    pub fn new(public_model: impl Into<String>) -> Self {
        Self {
            public_model: public_model.into(),
            id: format!("msg_{}", bicycle_protocol::session::new_request_id()),
            started: false,
            input_tokens: 0,
            output_tokens: 0,
            open_text_block: None,
            next_block_index: 0,
            tool_order: Vec::new(),
            tools: BTreeMap::new(),
            pending_stop: None,
            done: false,
        }
    }

    fn emit_event(out: &mut Vec<SseFrame>, name: &str, event: &anthropic_wire::MessageStreamEvent) {
        out.push(SseFrame {
            event: Some(name.to_owned()),
            data: serde_json::to_string(event).expect("MessageStreamEvent serializes"),
        });
    }

    fn ensure_start(&mut self, out: &mut Vec<SseFrame>) {
        if self.started {
            return;
        }
        self.started = true;
        let message = anthropic_wire::new_message(
            &self.id,
            &self.public_model,
            Vec::new(),
            None,
            None,
            &anthropic_wire::usage(self.input_tokens, 0),
        );
        Self::emit_event(
            out,
            "message_start",
            &anthropic_wire::event_message_start(&message),
        );
    }

    fn close_open_text(&mut self, out: &mut Vec<SseFrame>) {
        if let Some(index) = self.open_text_block.take() {
            Self::emit_event(
                out,
                "content_block_stop",
                &anthropic_wire::event_content_block_stop(index),
            );
        }
    }

    fn flush_tools(&mut self, out: &mut Vec<SseFrame>) {
        if self.tool_order.is_empty() {
            return;
        }
        self.close_open_text(out);
        for tool_index in std::mem::take(&mut self.tool_order) {
            let Some(tool) = self.tools.remove(&tool_index) else {
                continue;
            };
            let block_index = self.next_block_index;
            self.next_block_index += 1;
            let call_id = tool.id.filter(|s| !s.is_empty()).unwrap_or_else(|| {
                format!("toolu_{}", bicycle_protocol::session::new_request_id())
            });
            Self::emit_event(
                out,
                "content_block_start",
                &anthropic_wire::event_tool_use_start(block_index, &call_id, &tool.name),
            );
            if !tool.arguments.is_empty() {
                Self::emit_event(
                    out,
                    "content_block_delta",
                    &anthropic_wire::event_input_json_delta(block_index, &tool.arguments),
                );
            }
            Self::emit_event(
                out,
                "content_block_stop",
                &anthropic_wire::event_content_block_stop(block_index),
            );
        }
    }

    fn finalize(&mut self) -> Vec<SseFrame> {
        if self.done {
            return Vec::new();
        }
        self.done = true;
        let mut out = Vec::new();
        self.ensure_start(&mut out);
        self.close_open_text(&mut out);
        self.flush_tools(&mut out);
        // OpenAI usage (including prompt tokens) arrives after content chunks,
        // so report both token counts on `message_delta` once known.
        let stop = self
            .pending_stop
            .clone()
            .unwrap_or(anthropic_wire::StopReason::EndTurn);
        out.push(SseFrame::named(
            "message_delta",
            &json!({
                "type": "message_delta",
                "delta": { "stop_reason": stop.as_str(), "stop_sequence": null },
                "usage": { "input_tokens": self.input_tokens, "output_tokens": self.output_tokens },
            }),
        ));
        Self::emit_event(
            &mut out,
            "message_stop",
            &anthropic_wire::event_message_stop(),
        );
        out
    }
}

impl SseConverter for ChatToAnthropicStream {
    fn push(&mut self, frame: SseFrame) -> Vec<SseFrame> {
        if self.done {
            return Vec::new();
        }
        if frame.data == openai::SSE_DONE {
            return self.finalize();
        }
        let Ok(value) = serde_json::from_str::<Value>(&frame.data) else {
            return Vec::new();
        };
        let mut out = Vec::new();

        if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("upstream returned an error")
                .to_owned();
            return self.fail(&message);
        }

        if let Some(id) = value.get("id").and_then(Value::as_str)
            && id.starts_with("chatcmpl-")
            && !self.started
        {
            self.id = format!("msg_{}", id.trim_start_matches("chatcmpl-"));
        }
        if let Some(prompt) = value
            .pointer("/usage/prompt_tokens")
            .and_then(Value::as_i64)
        {
            self.input_tokens = prompt;
        }
        if let Some(completion) = value
            .pointer("/usage/completion_tokens")
            .and_then(Value::as_i64)
        {
            self.output_tokens = completion;
        }

        if let Some(choice) = value.pointer("/choices/0") {
            if let Some(delta) = choice.get("delta") {
                if let Some(text) = delta.get("content").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    self.ensure_start(&mut out);
                    let block_index = match self.open_text_block {
                        Some(idx) => idx,
                        None => {
                            let idx = self.next_block_index;
                            self.next_block_index += 1;
                            self.open_text_block = Some(idx);
                            Self::emit_event(
                                &mut out,
                                "content_block_start",
                                &anthropic_wire::event_text_start(idx),
                            );
                            idx
                        }
                    };
                    Self::emit_event(
                        &mut out,
                        "content_block_delta",
                        &anthropic_wire::event_text_delta(block_index, text),
                    );
                }

                if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                    self.ensure_start(&mut out);
                    for call in calls {
                        let tool_index =
                            call.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
                        let entry = self.tools.entry(tool_index).or_insert_with(|| {
                            self.tool_order.push(tool_index);
                            PendingToolArgs {
                                id: None,
                                name: String::new(),
                                arguments: String::new(),
                            }
                        });
                        if let Some(id) = call.get("id").and_then(Value::as_str)
                            && !id.is_empty()
                            && entry.id.is_none()
                        {
                            entry.id = Some(id.to_owned());
                        }
                        if entry.name.is_empty()
                            && let Some(name) =
                                call.pointer("/function/name").and_then(Value::as_str)
                            && !name.is_empty()
                        {
                            entry.name = name.to_owned();
                        }
                        if let Some(args) =
                            call.pointer("/function/arguments").and_then(Value::as_str)
                        {
                            entry.arguments.push_str(args);
                        }
                    }
                }
            }
            if let Some(finish) = choice.get("finish_reason").and_then(Value::as_str) {
                self.close_open_text(&mut out);
                self.flush_tools(&mut out);
                self.pending_stop = Some(finish_to_anthropic(Some(finish)));
            }
        }
        out
    }

    fn finish(&mut self) -> Vec<SseFrame> {
        self.finalize()
    }

    fn fail(&mut self, message: &str) -> Vec<SseFrame> {
        if self.done {
            return Vec::new();
        }
        self.done = true;
        vec![SseFrame::named(
            "error",
            &json!({ "type": "error", "error": { "type": "api_error", "message": message } }),
        )]
    }
}

#[derive(Clone)]
struct ToolItemState {
    item_id: String,
    call_id: String,
    name: String,
    arguments: String,
    output_index: u32,
}

/// OpenAI chat completion SSE → Responses API SSE (`response.*` events + `[DONE]`).
pub struct ChatToResponsesStream {
    response_id: String,
    public_model: String,
    seq: u64,
    started: bool,
    done: bool,
    message_id: String,
    text_output_index: Option<u32>,
    text_open: bool,
    text: String,
    next_output_index: u32,
    tools: BTreeMap<u32, ToolItemState>,
    completed_items: Vec<(u32, responses_wire::OutputItem)>,
    usage: Option<responses_wire::ResponseUsage>,
    incomplete: bool,
}

impl ChatToResponsesStream {
    pub fn new(response_id: impl Into<String>, public_model: impl Into<String>) -> Self {
        Self {
            response_id: response_id.into(),
            public_model: public_model.into(),
            seq: 0,
            started: false,
            done: false,
            message_id: format!("msg_{}", bicycle_protocol::session::new_request_id()),
            text_output_index: None,
            text_open: false,
            text: String::new(),
            next_output_index: 0,
            tools: BTreeMap::new(),
            completed_items: Vec::new(),
            usage: None,
            incomplete: false,
        }
    }

    fn next_seq(&mut self) -> u64 {
        let seq = self.seq;
        self.seq += 1;
        seq
    }

    fn emit(out: &mut Vec<SseFrame>, event: &responses_wire::ResponseStreamEvent) {
        let name = responses_wire::event_name(event);
        let data = serde_json::to_string(event).expect("ResponseStreamEvent serializes");
        out.push(SseFrame {
            event: Some(name.to_owned()),
            data,
        });
    }

    fn skeleton(&self, status: responses_wire::ResponseStatus) -> responses_wire::Response {
        responses_wire::new_response(
            &self.response_id,
            &self.public_model,
            bicycle_protocol::time::now_unix(),
            status,
        )
    }

    fn ensure_created(&mut self, out: &mut Vec<SseFrame>) {
        if self.started {
            return;
        }
        self.started = true;
        let event = responses_wire::response_created(
            0,
            self.skeleton(responses_wire::ResponseStatus::InProgress),
        );
        self.seq = 1;
        Self::emit(out, &event);
    }

    fn close_text(&mut self, out: &mut Vec<SseFrame>) {
        let Some(output_index) = self.text_output_index.take() else {
            return;
        };
        if self.text_open {
            let done_text = responses_wire::response_output_text_done(
                self.next_seq(),
                &self.message_id,
                output_index,
                self.text.clone(),
            );
            Self::emit(out, &done_text);
            let part_done = responses_wire::response_content_part_done(
                self.next_seq(),
                &self.message_id,
                output_index,
                responses_wire::output_part(self.text.clone()),
            );
            Self::emit(out, &part_done);
            self.text_open = false;
        }
        let item = responses_wire::output_message(
            &self.message_id,
            responses_wire::OutputStatus::Completed,
            vec![responses_wire::output_message_part(self.text.clone())],
        );
        let item_done =
            responses_wire::response_output_item_done(self.next_seq(), output_index, item.clone());
        Self::emit(out, &item_done);
        self.completed_items.push((output_index, item));
        self.text.clear();
        self.message_id = format!("msg_{}", bicycle_protocol::session::new_request_id());
    }

    fn finalize(&mut self) -> Vec<SseFrame> {
        if self.done {
            return Vec::new();
        }
        self.done = true;
        let mut out = Vec::new();
        self.ensure_created(&mut out);
        self.close_text(&mut out);

        let mut tools: Vec<ToolItemState> = self.tools.values().cloned().collect();
        tools.sort_by_key(|t| t.output_index);
        for tool in tools {
            let done_args = responses_wire::response_function_call_arguments_done(
                self.next_seq(),
                &tool.item_id,
                Some(tool.name.clone()),
                tool.output_index,
                tool.arguments.clone(),
            );
            Self::emit(&mut out, &done_args);
            let item = responses_wire::output_function_call(
                &tool.item_id,
                &tool.call_id,
                &tool.name,
                &tool.arguments,
                responses_wire::OutputStatus::Completed,
            );
            let done_item = responses_wire::response_output_item_done(
                self.next_seq(),
                tool.output_index,
                item.clone(),
            );
            Self::emit(&mut out, &done_item);
            self.completed_items.push((tool.output_index, item));
        }
        self.completed_items.sort_by_key(|(idx, _)| *idx);
        let final_items = std::mem::take(&mut self.completed_items)
            .into_iter()
            .map(|(_, item)| item)
            .collect();

        let mut response = self.skeleton(if self.incomplete {
            responses_wire::ResponseStatus::Incomplete
        } else {
            responses_wire::ResponseStatus::Completed
        });
        if self.incomplete {
            response.incomplete_details = Some(responses_wire::IncompleteDetails {
                reason: "max_output_tokens".into(),
            });
        }
        response.usage = self.usage.clone();
        response.output = final_items;
        let completed = responses_wire::response_completed(self.next_seq(), response);
        Self::emit(&mut out, &completed);
        out.push(SseFrame::data_only(responses_wire::SSE_DONE));
        out
    }

    fn fail_events(&mut self, message: &str) -> Vec<SseFrame> {
        if self.done {
            return Vec::new();
        }
        self.done = true;
        let mut out = Vec::new();
        self.ensure_created(&mut out);
        let mut response = self.skeleton(responses_wire::ResponseStatus::Failed);
        response.error = Some(responses_wire::ResponseError {
            code: responses_wire::ResponseErrorCode::ServerError,
            message: message.to_owned(),
            misalignment: None,
            param: None,
            r#type: Some("server_error".into()),
        });
        Self::emit(
            &mut out,
            &responses_wire::response_failed(self.next_seq(), response),
        );
        out
    }
}

impl SseConverter for ChatToResponsesStream {
    fn push(&mut self, frame: SseFrame) -> Vec<SseFrame> {
        if self.done {
            return Vec::new();
        }
        if frame.data == openai::SSE_DONE {
            return self.finalize();
        }
        let Ok(value) = serde_json::from_str::<Value>(&frame.data) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        self.ensure_created(&mut out);

        if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("upstream stream error")
                .to_owned();
            return self.fail_events(&message);
        }

        if let Some(usage) = value.get("usage").filter(|u| !u.is_null()) {
            self.usage = Some(responses_wire::response_usage(
                usage
                    .get("prompt_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32,
                usage
                    .get("completion_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32,
            ));
        }

        if let Some(choice) = value.pointer("/choices/0") {
            if let Some(content) = choice
                .pointer("/delta/content")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
            {
                let output_index = match self.text_output_index {
                    Some(idx) => idx,
                    None => {
                        let idx = self.next_output_index;
                        self.next_output_index += 1;
                        self.text_output_index = Some(idx);
                        idx
                    }
                };
                if !self.text_open {
                    self.text_open = true;
                    let item = responses_wire::output_message(
                        &self.message_id,
                        responses_wire::OutputStatus::InProgress,
                        Vec::new(),
                    );
                    let added = responses_wire::response_output_item_added(
                        self.next_seq(),
                        output_index,
                        item,
                    );
                    Self::emit(&mut out, &added);
                    let part = responses_wire::response_content_part_added(
                        self.next_seq(),
                        &self.message_id,
                        output_index,
                        responses_wire::output_part(""),
                    );
                    Self::emit(&mut out, &part);
                }
                self.text.push_str(content);
                let delta = responses_wire::response_output_text_delta(
                    self.next_seq(),
                    &self.message_id,
                    output_index,
                    content,
                );
                Self::emit(&mut out, &delta);
            }

            if let Some(calls) = choice
                .pointer("/delta/tool_calls")
                .and_then(Value::as_array)
            {
                for call in calls {
                    let tool_index = call.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
                    if !self.tools.contains_key(&tool_index) {
                        // Close any open text item so item lifecycle and indices are contiguous.
                        self.close_text(&mut out);
                        let output_index = self.next_output_index;
                        self.next_output_index += 1;
                        let item_id = format!("fc_{}", bicycle_protocol::session::new_request_id());
                        let call_id = call
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|id| !id.is_empty())
                            .map(str::to_owned)
                            .unwrap_or_else(|| {
                                format!("call_{}", bicycle_protocol::session::new_request_id())
                            });
                        let name = call
                            .pointer("/function/name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        self.tools.insert(
                            tool_index,
                            ToolItemState {
                                item_id: item_id.clone(),
                                call_id: call_id.clone(),
                                name: name.clone(),
                                arguments: String::new(),
                                output_index,
                            },
                        );
                        let item = responses_wire::output_function_call(
                            &item_id,
                            &call_id,
                            &name,
                            "",
                            responses_wire::OutputStatus::InProgress,
                        );
                        let added = responses_wire::response_output_item_added(
                            self.next_seq(),
                            output_index,
                            item,
                        );
                        Self::emit(&mut out, &added);
                    }
                    let state = self.tools.get_mut(&tool_index).expect("inserted above");
                    if state.name.is_empty()
                        && let Some(name) = call.pointer("/function/name").and_then(Value::as_str)
                    {
                        state.name = name.to_owned();
                    }
                    if let Some(args) = call
                        .pointer("/function/arguments")
                        .and_then(Value::as_str)
                        .filter(|a| !a.is_empty())
                    {
                        let (item_id, output_index) = {
                            state.arguments.push_str(args);
                            (state.item_id.clone(), state.output_index)
                        };
                        let delta_event = responses_wire::response_function_call_arguments_delta(
                            self.next_seq(),
                            &item_id,
                            output_index,
                            args,
                        );
                        Self::emit(&mut out, &delta_event);
                    }
                }
            }
            if choice.get("finish_reason").and_then(Value::as_str) == Some("length") {
                self.incomplete = true;
            }
        }
        out
    }

    fn finish(&mut self) -> Vec<SseFrame> {
        self.finalize()
    }

    fn fail(&mut self, message: &str) -> Vec<SseFrame> {
        self.fail_events(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bicycle_protocol::responses::CreateResponse;

    fn frames_to_json(frames: Vec<SseFrame>) -> Vec<Value> {
        frames
            .into_iter()
            .filter(|f| f.data != openai::SSE_DONE)
            .map(|f| serde_json::from_str(&f.data).unwrap())
            .collect()
    }

    #[test]
    fn sse_parser_handles_split_bytes_crlf_comments_and_multiline() {
        let raw =
            ": ping\r\nevent: text\r\ndata: {\"a\":\"你\"}\r\n\r\ndata: line1\ndata: line2\n\n";
        let mut parser = SseParser::default();
        let mut out = Vec::new();
        for byte in raw.as_bytes().chunks(3) {
            out.extend(parser.feed(byte));
        }
        out.extend(parser.flush());
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].event.as_deref(), Some("text"));
        assert_eq!(out[0].data, "{\"a\":\"你\"}");
        assert_eq!(out[1].data, "line1\nline2");
    }

    #[test]
    fn chat_to_anthropic_extracts_system_merges_tools_and_maps_choice() {
        let body = json!({
            "model": "ignored",
            "messages": [
                {"role": "system", "content": "Be terse."},
                {"role": "user", "content": "read a"},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "read", "arguments": "{\"p\":\"a\"}"}}
                ]},
                {"role": "tool", "tool_call_id": "c1", "content": "A"},
                {"role": "tool", "tool_call_id": "c2", "content": "B"}
            ],
            "max_completion_tokens": 512,
            "temperature": 0.1,
            "top_k": 20,
            "stop": "END",
            "tools": [{"type": "function", "function": {"name": "read", "parameters": {"type": "object"}}}],
            "tool_choice": {"type": "function", "function": {"name": "read"}},
            "stream": true
        });
        let out = chat_to_anthropic(&body, "claude-x", 4096).unwrap();
        assert_eq!(out["model"], "claude-x");
        assert_eq!(out["max_tokens"], 512);
        assert_eq!(out["system"], "Be terse.");
        assert_eq!(out["stop_sequences"], json!(["END"]));
        assert_eq!(out["temperature"], 0.1);
        assert_eq!(out["top_k"], 20);
        assert_eq!(out["tools"][0]["input_schema"], json!({"type": "object"}));
        assert_eq!(out["tool_choice"], json!({"type": "tool", "name": "read"}));
        // system removed + user + assistant + merged user tool_results = 3
        assert_eq!(out["messages"].as_array().unwrap().len(), 3);
        let tool_turn = &out["messages"][2];
        assert_eq!(tool_turn["role"], "user");
        assert_eq!(tool_turn["content"].as_array().unwrap().len(), 2);

        let none = chat_to_anthropic(
            &json!({
                "messages": [{"role": "user", "content": "hi"}],
                "tools": [{"type": "function", "function": {"name": "f"}}],
                "tool_choice": "none"
            }),
            "m",
            128,
        )
        .unwrap();
        assert!(none.get("tools").is_none());
        assert_eq!(none["max_tokens"], 128);
    }

    #[test]
    fn anthropic_to_chat_flattens_tool_blocks_and_choice() {
        let body = json!({
            "model": "m",
            "max_tokens": 300,
            "system": [{"type": "text", "text": "sys"}],
            "messages": [
                {"role": "user", "content": "go"},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "calling"},
                    {"type": "tool_use", "id": "t1", "name": "run", "input": {"cmd": "ls"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": "ok"},
                    {"type": "text", "text": "thanks"}
                ]}
            ],
            "tools": [{"name": "run", "description": "Run", "input_schema": {"type": "object"}}],
            "tool_choice": {"type": "any"},
            "stop_sequences": ["STOP"],
            "stream": true
        });
        let out = anthropic_to_chat(&body, "gpt-x").unwrap();
        assert_eq!(out["model"], "gpt-x");
        assert_eq!(out["max_tokens"], 300);
        assert_eq!(out["stream_options"]["include_usage"], true);
        assert_eq!(out["stop"], json!(["STOP"]));
        assert_eq!(out["tool_choice"], "required");
        let msgs = out["messages"].as_array().unwrap();
        assert_eq!(msgs[0], json!({"role": "system", "content": "sys"}));
        assert_eq!(
            msgs[2]["tool_calls"][0]["function"]["arguments"],
            "{\"cmd\":\"ls\"}"
        );
        assert_eq!(msgs[3]["role"], "tool");
        assert_eq!(msgs[3]["tool_call_id"], "t1");
        assert_eq!(msgs[4], json!({"role": "user", "content": "thanks"}));
    }

    #[test]
    fn responses_to_chat_supports_function_items_tools_and_json_schema() {
        let raw = json!({
            "model": "auto",
            "instructions": "Answer carefully",
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"type": "function_call", "name": "f", "arguments": "{\"x\":1}", "call_id": "c1"},
                {"type": "function_call_output", "call_id": "c1", "output": "42"}
            ],
            "tools": [{"type": "function", "name": "f", "parameters": {"type": "object"}}],
            "tool_choice": {"type": "function", "name": "f"},
            "text": {"format": {"type": "json_schema", "name": "s", "schema": {"type": "object"}}}
        });
        let req: CreateResponse = serde_json::from_value(raw).unwrap();
        let body = responses_to_chat(&req, "m-up", 512).unwrap();
        assert_eq!(body["model"], "m-up");
        assert_eq!(body["max_tokens"], 512);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[1]["role"], "user");
        assert_eq!(msgs[1]["content"], json!("hi"));
        assert_eq!(msgs[2]["role"], "assistant");
        assert_eq!(
            msgs[2]["tool_calls"][0],
            json!({
                "id": "c1",
                "type": "function",
                "function": {"name": "f", "arguments": "{\"x\":1}"}
            })
        );
        assert_eq!(msgs[3]["role"], "tool");
        assert_eq!(msgs[3]["tool_call_id"], json!("c1"));
        assert_eq!(msgs[3]["content"], json!("42"));
        assert_eq!(
            body["tool_choice"],
            json!({"type": "function", "function": {"name": "f"}})
        );
        assert_eq!(body["response_format"]["type"], "json_schema");
        assert_eq!(body["response_format"]["json_schema"]["name"], "s");
    }

    #[test]
    fn anthropic_message_with_tool_use_maps_to_openai_tool_calls() {
        let msg = json!({
            "id": "msg_123", "type": "message", "role": "assistant", "model": "claude",
            "content": [
                {"type": "text", "text": "let me"},
                {"type": "tool_use", "id": "toolu_1", "name": "search", "input": {"q": "rust"}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });
        let chat = anthropic_to_chat_message(&msg, "public-m", 100).unwrap();
        assert_eq!(chat["model"], "public-m");
        assert_eq!(chat["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(
            chat["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            "search"
        );
        assert_eq!(chat["usage"]["total_tokens"], 15);

        let back = chat_to_anthropic_message(&chat, "public-m").unwrap();
        assert_eq!(back["stop_reason"], "tool_use");
        assert_eq!(back["content"][1]["input"], json!({"q": "rust"}));
    }

    #[test]
    fn anthropic_stream_to_chat_handles_text_and_tool_blocks_once() {
        let events = [
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_9\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"c\",\"content\":[],\"usage\":{\"input_tokens\":7,\"output_tokens\":1}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"run\",\"input\":{}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"a\\\":\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"1}\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":12}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ];
        let mut parser = SseParser::default();
        let mut converter = AnthropicToChatStream::new("public", true);
        let mut out = Vec::new();
        for ev in events {
            for frame in parser.feed(ev.as_bytes()) {
                out.extend(converter.push(frame));
            }
        }
        assert!(
            converter.finish().is_empty(),
            "finish after message_stop is a no-op"
        );

        let jsons = frames_to_json(out);
        assert_eq!(jsons[0]["choices"][0]["delta"]["role"], "assistant");
        assert_eq!(jsons[1]["choices"][0]["delta"]["content"], "Hi");
        assert_eq!(jsons[2]["choices"][0]["delta"]["tool_calls"][0]["index"], 0);
        assert_eq!(jsons[2]["choices"][0]["delta"]["tool_calls"][0]["id"], "t1");
        assert_eq!(
            jsons[3]["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
            "{\"a\":"
        );
        assert_eq!(
            jsons[4]["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
            "1}"
        );
        assert_eq!(jsons[5]["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(jsons[6]["usage"]["total_tokens"], 19);
    }

    #[test]
    fn chat_stream_to_anthropic_groups_tool_deltas_and_uses_usage() {
        let chunks = [
            json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [{"index": 0, "delta": {"role": "assistant", "content": "Let "}, "finish_reason": null}]}),
            json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [{"index": 0, "delta": {"content": "me"}, "finish_reason": null}]}),
            json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "run", "arguments": "{\"c\":"}}]}, "finish_reason": null}]}),
            json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "\"ls\"}"}}]}, "finish_reason": null}]}),
            json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
            json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [], "usage": {"prompt_tokens": 8, "completion_tokens": 22, "total_tokens": 30}}),
        ];
        let mut converter = ChatToAnthropicStream::new("m-public");
        let mut out = Vec::new();
        for c in chunks {
            out.extend(converter.push(SseFrame::data_only(c.to_string())));
        }
        out.extend(converter.push(SseFrame::data_only(openai::SSE_DONE)));
        assert!(converter.finish().is_empty());

        let names: Vec<_> = out
            .iter()
            .filter(|f| f.data != openai::SSE_DONE)
            .map(|f| f.event.as_deref().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop",
            ]
        );
        let first: Value = serde_json::from_str(&out[0].data).unwrap();
        assert_eq!(first["message"]["id"], "msg_1");
        let text_delta: Value = serde_json::from_str(&out[2].data).unwrap();
        assert_eq!(text_delta["delta"]["text"], "Let ");
        let v: Value = serde_json::from_str(&out[6].data).unwrap();
        assert_eq!(v["delta"]["partial_json"], "{\"c\":\"ls\"}");
        let md: Value = serde_json::from_str(&out[8].data).unwrap();
        assert_eq!(md["delta"]["stop_reason"], "tool_use");
        assert_eq!(md["usage"]["input_tokens"], 8);
        assert_eq!(md["usage"]["output_tokens"], 22);
    }

    #[test]
    fn chained_anthropic_to_responses_emits_function_call_events_and_usage() {
        let anthropic_sse = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_2\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"c\",\"content\":[],\"usage\":{\"input_tokens\":11,\"output_tokens\":1}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t9\",\"name\":\"lookup\",\"input\":{}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"id\\\":7}\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":6}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        let mut chain = ChainConverter {
            first: AnthropicToChatStream::new("m", true),
            second: ChatToResponsesStream::new("resp_1", "m"),
        };
        let mut parser = SseParser::default();
        let mut out = Vec::new();
        for byte_chunk in anthropic_sse.as_bytes().chunks(17) {
            for frame in parser.feed(byte_chunk) {
                out.extend(chain.push(frame));
            }
        }
        out.extend(chain.finish());
        let names: Vec<_> = out
            .iter()
            .map(|f| f.event.as_deref().unwrap_or("[DONE]"))
            .collect();
        assert_eq!(names[0], "response.created");
        assert!(names.contains(&"response.output_item.added"));
        assert!(names.contains(&"response.function_call_arguments.delta"));
        assert!(names.contains(&"response.function_call_arguments.done"));
        assert_eq!(names[names.len() - 2], "response.completed");
        assert_eq!(names.last(), Some(&"[DONE]"));

        let completed: Value = serde_json::from_str(&out[names.len() - 2].data).unwrap();
        assert_eq!(completed["response"]["output"][0]["type"], "function_call");
        assert_eq!(completed["response"]["output"][0]["name"], "lookup");
        assert_eq!(
            completed["response"]["output"][0]["arguments"],
            "{\"id\":7}"
        );
        assert_eq!(completed["response"]["usage"]["input_tokens"], 11);
        assert_eq!(completed["response"]["usage"]["output_tokens"], 6);
    }

    #[test]
    fn responses_stream_flushes_cleanly_on_eof_without_done() {
        let mut converter = ChatToResponsesStream::new("resp_x", "m");
        let mut out = converter.push(SseFrame::data_only(
            json!({
                "id": "c1", "object": "chat.completion.chunk", "created": 1, "model": "m",
                "choices": [{"index": 0, "delta": {"content": "partial"}, "finish_reason": null}]
            })
            .to_string(),
        ));
        out.extend(converter.finish());
        assert!(converter.finish().is_empty());
        let names: Vec<_> = out
            .iter()
            .map(|f| f.event.as_deref().unwrap_or("[DONE]"))
            .collect();
        assert!(names.contains(&"response.completed"));
        assert_eq!(names.last(), Some(&"[DONE]"));
    }

    #[test]
    fn sse_parser_eof_without_blank_line_emits_event_once() {
        let mut parser = SseParser::default();
        assert!(
            parser
                .feed(b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n")
                .is_empty()
        );
        let frames = parser.flush();
        assert_eq!(frames.len(), 1, "{frames:?}");
        assert_eq!(frames[0].event.as_deref(), Some("message_stop"));
        assert_eq!(frames[0].data, "{\"type\":\"message_stop\"}");

        // Multi-line data + unterminated final data line without newline at EOF.
        let mut p2 = SseParser::default();
        p2.feed(b"data: one\ndata: two");
        let f2 = p2.flush();
        assert_eq!(f2.len(), 1, "{f2:?}");
        assert_eq!(f2[0].data, "one\ntwo");
    }

    #[test]
    fn chat_to_anthropic_interleaved_tools_never_touch_closed_blocks() {
        let chunks = [
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "c0", "function": {"name": "a", "arguments": "{\"x\":"}},
                {"index": 1, "id": "c1", "function": {"name": "b", "arguments": "{\"y\":"}}
            ]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "function": {"arguments": "1}"}},
                {"index": 1, "function": {"arguments": "2}"}}
            ]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        ];
        let mut conv = ChatToAnthropicStream::new("m");
        let mut events: Vec<(String, Value)> = Vec::new();
        for c in chunks {
            for f in conv.push(SseFrame::data_only(c.to_string())) {
                if f.event.is_some() {
                    events.push((
                        f.event.clone().unwrap(),
                        serde_json::from_str(&f.data).unwrap(),
                    ));
                }
            }
        }
        for f in conv.finish() {
            if let Some(name) = f.event {
                events.push((name, serde_json::from_str(&f.data).unwrap()));
            }
        }
        // No `message_stop` in `finish()` because finish_reason already flushed tools.
        // Reassemble tool JSON per block index and assert strict lifecycle order.
        let mut per_block: BTreeMap<i64, (String, String, String)> = BTreeMap::new();
        let mut open_idx: std::collections::BTreeSet<i64> = std::collections::BTreeSet::new();
        for (name, value) in &events {
            let idx = value.get("index").and_then(Value::as_i64).unwrap_or(-1);
            match name.as_str() {
                "content_block_start" => {
                    assert!(open_idx.insert(idx), "block reopened: {idx}");
                    per_block.insert(
                        idx,
                        (
                            value["content_block"]["id"]
                                .as_str()
                                .unwrap_or("")
                                .to_owned(),
                            value["content_block"]["name"]
                                .as_str()
                                .unwrap_or("")
                                .to_owned(),
                            String::new(),
                        ),
                    );
                }
                "content_block_delta" => {
                    assert!(open_idx.contains(&idx), "delta on closed block {idx}");
                    per_block
                        .get_mut(&idx)
                        .unwrap()
                        .2
                        .push_str(value["delta"]["partial_json"].as_str().unwrap());
                }
                "content_block_stop" => {
                    assert!(open_idx.remove(&idx), "unmatched block_stop {idx}");
                }
                _ => {}
            }
        }
        assert!(open_idx.is_empty());
        assert_eq!(
            per_block.get(&0).map(|t| (&t.1, &t.2)),
            Some((&"a".to_owned(), &"{\"x\":1}".to_owned()))
        );
        assert_eq!(
            per_block.get(&1).map(|t| (&t.1, &t.2)),
            Some((&"b".to_owned(), &"{\"y\":2}".to_owned()))
        );
    }

    #[test]
    fn chat_to_responses_tool_after_text_indices_and_lifecycle() {
        let chunks = [
            json!({"choices": [{"delta": {"content": "Before"}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "f", "arguments": "{}"}}]}, "finish_reason": "tool_calls"}]}),
        ];
        let mut conv = ChatToResponsesStream::new("resp_t", "m");
        let mut parsed: Vec<Value> = Vec::new();
        for c in chunks {
            for f in conv.push(SseFrame::data_only(c.to_string())) {
                if f.data != openai::SSE_DONE {
                    parsed.push(serde_json::from_str(&f.data).unwrap());
                }
            }
        }
        for f in conv.finish() {
            if f.data != openai::SSE_DONE {
                parsed.push(serde_json::from_str(&f.data).unwrap());
            }
        }
        for ev in &parsed {
            let ty = ev["type"].as_str().unwrap_or("");
            if ty.starts_with("response.output_text.") || ty.starts_with("response.content_part.") {
                assert_eq!(ev["output_index"], json!(0), "{ev}");
            }
        }
        let completed = parsed
            .iter()
            .find(|e| e["type"] == "response.completed")
            .unwrap();
        let output = completed["response"]["output"].as_array().unwrap();
        assert_eq!(output.len(), 2, "{completed}");
        assert_eq!(output[0]["type"], json!("message"));
        assert_eq!(output[1]["type"], json!("function_call"));
        // First item's done event precedes second item's added event.
        let pos = |needle: &str, pred: &dyn Fn(&Value) -> bool| {
            parsed
                .iter()
                .position(|e| e["type"] == needle && pred(e))
                .unwrap()
        };
        let first_done = pos("response.output_item.done", &|e| {
            e["output_index"] == json!(0)
        });
        let second_added = pos("response.output_item.added", &|e| {
            e["output_index"] == json!(1)
        });
        assert!(first_done < second_added, "{parsed:#?}");
    }

    #[test]
    fn malformed_tool_input_and_cached_usage_and_fail() {
        let body = json!({
            "model": "m", "max_tokens": 10,
            "messages": [{"role": "assistant", "content": null, "tool_calls": [
                {"id": "t1", "type": "function", "function": {"name": "f", "arguments": "{broken"}}
            ]}]
        });
        let a = chat_to_anthropic(&body, "m", 10).unwrap();
        assert_eq!(a["messages"][0]["content"][0]["input"], json!({}));

        let msg = json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "c",
            "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn",
            "usage": {"input_tokens": 20, "cache_read_input_tokens": 40, "cache_creation_input_tokens": 5, "output_tokens": 3}
        });
        let chat = anthropic_to_chat_message(&msg, "pub", 1).unwrap();
        assert_eq!(chat["usage"]["prompt_tokens"], json!(65));

        let mut c1 = AnthropicToChatStream::new("pub", true);
        let f1 = c1.fail("boom");
        assert!(f1.iter().any(|f| f.data.contains("\"error\"")));
        assert!(
            !c1.finish()
                .iter()
                .any(|f| f.data.contains("chat.completion"))
        );

        let mut c2 = ChatToAnthropicStream::new("pub");
        let f2 = c2.fail("boom");
        assert!(f2.iter().any(|f| f.event.as_deref() == Some("error")));
        assert!(c2.finish().is_empty());

        let mut c3 = ChatToResponsesStream::new("r", "m");
        let f3 = c3.fail("boom");
        assert!(
            f3.iter()
                .any(|f| f.event.as_deref() == Some("response.failed"))
        );
        assert!(c3.finish().is_empty());
    }
}
