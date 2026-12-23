//! Anthropic-compatible wire types backed by the official `anthropic` SDK.

use anthropic::Nullable;
use serde_json::{Value, json};

pub use anthropic::types::messages::{
    ContentBlock, ContentBlockDelta, ContentBlockDeltaEvent, ContentBlockParam,
    ContentBlockStartEvent, ContentBlockStartEventContentBlock, ContentBlockStopEvent,
    InputJsonDelta, Message, MessageContentParam, MessageCountTokensParams, MessageCreateParams,
    MessageCreateSystem, MessageDeltaEvent, MessageDeltaEventDelta, MessageDeltaUsage,
    MessageParam, MessageStartEvent, MessageStopEvent, MessageStreamEvent, MessageTokensCount,
    Metadata, StopReason, TextBlock, TextBlockParam, TextDelta, Tool, ToolChoice,
    ToolResultBlockParamContent, ToolUnion, ToolUseBlock, Usage,
};
pub use anthropic::types::shared::{ErrorObject, ErrorResponse};

pub type MessagesResponse = Message;
pub type StreamEvent = MessageStreamEvent;

fn from_wire<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).expect("Anthropic wire value matches the SDK type")
}

/// Token usage (`input_tokens` / `output_tokens`).
pub fn usage(input_tokens: i64, output_tokens: i64) -> Usage {
    from_wire(json!({ "input_tokens": input_tokens, "output_tokens": output_tokens }))
}

/// Non-streaming message response (or `message_start` skeleton when `content` is empty).
pub fn new_message(
    id: &str,
    model: &str,
    content: Vec<ContentBlock>,
    stop_reason: Option<StopReason>,
    stop_sequence: Option<String>,
    usage: &Usage,
) -> Message {
    let stop = stop_reason.as_ref().map(StopReason::as_str);
    from_wire(json!({
        "id": id,
        "model": model,
        "content": content,
        "stop_reason": stop,
        "stop_sequence": stop_sequence,
        "usage": usage,
    }))
}

pub fn text_block(text: impl Into<String>) -> ContentBlock {
    from_wire(json!({ "type": "text", "text": text.into() }))
}

pub fn tool_use_block(id: &str, name: &str, input: Value) -> ContentBlock {
    from_wire(json!({ "type": "tool_use", "id": id, "name": name, "input": input }))
}

pub fn event_message_start(message: &Message) -> MessageStreamEvent {
    from_wire(json!({ "type": "message_start", "message": message }))
}

pub fn event_text_start(index: i64) -> MessageStreamEvent {
    from_wire(json!({
        "type": "content_block_start",
        "index": index,
        "content_block": { "type": "text", "text": "" },
    }))
}

pub fn event_tool_use_start(index: i64, id: &str, name: &str) -> MessageStreamEvent {
    from_wire(json!({
        "type": "content_block_start",
        "index": index,
        "content_block": { "type": "tool_use", "id": id, "name": name, "input": {} },
    }))
}

pub fn event_text_delta(index: i64, text: impl Into<String>) -> MessageStreamEvent {
    from_wire(json!({
        "type": "content_block_delta",
        "index": index,
        "delta": { "type": "text_delta", "text": text.into() },
    }))
}

pub fn event_input_json_delta(index: i64, partial_json: impl Into<String>) -> MessageStreamEvent {
    from_wire(json!({
        "type": "content_block_delta",
        "index": index,
        "delta": { "type": "input_json_delta", "partial_json": partial_json.into() },
    }))
}

pub fn event_content_block_stop(index: i64) -> MessageStreamEvent {
    from_wire(json!({ "type": "content_block_stop", "index": index }))
}

pub fn event_message_delta(
    stop_reason: StopReason,
    stop_sequence: Option<String>,
    output_tokens: i64,
) -> MessageStreamEvent {
    from_wire(json!({
        "type": "message_delta",
        "delta": { "stop_reason": stop_reason.as_str(), "stop_sequence": stop_sequence },
        "usage": { "output_tokens": output_tokens },
    }))
}

pub fn event_message_stop() -> MessageStreamEvent {
    from_wire(json!({ "type": "message_stop" }))
}

/// Anthropic non-streaming HTTP error envelope (SDK `ErrorResponse` + `ErrorObject`).
pub fn error_response(kind: &str, message: impl Into<String>) -> ErrorResponse {
    from_wire(json!({
        "type": "error",
        "error": { "type": kind, "message": message.into() },
    }))
}

/// SSE `error` event payload (`MessageStreamEvent` has no `error` variant in the SDK).
pub fn error_event_value(kind: &str, message: &str) -> Value {
    json!({
        "type": "error",
        "error": { "type": kind, "message": message },
    })
}

/// Text of a system prompt (plain string or text blocks).
pub fn system_text(system: &MessageCreateSystem) -> String {
    match system {
        MessageCreateSystem::Text(text) => text.clone(),
        MessageCreateSystem::Blocks(blocks) => blocks
            .iter()
            .map(|block| block.text.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Role of a message parameter (`"user"` or `"assistant"`).
pub fn message_role(message: &MessageParam) -> &'static str {
    match message {
        MessageParam::Assistant(_) => "assistant",
        _ => "user",
    }
}

/// Flattened plain text of a message parameter.
pub fn message_text(message: &MessageParam) -> String {
    let Some(content) = message.content() else {
        return String::new();
    };
    match &*content {
        MessageContentParam::Text(text) => text.clone(),
        MessageContentParam::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlockParam::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Session affinity key derived from SDK `metadata.user_id`.
pub fn affinity(params: &MessageCreateParams) -> Option<&str> {
    params.metadata.as_ref().and_then(|m| match &m.user_id {
        Nullable::Some(id) if !id.is_empty() => Some(id.as_str()),
        _ => None,
    })
}

/// Sampling parameters sent as additional Anthropic body keys.
///
/// `MessageCreateParams` has no typed `temperature` / `top_p` / `top_k` fields
/// in `anthropic` 0.5; its deserializer keeps them as unknown fields and
/// re-serializes them on the wire.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SamplingOverrides {
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub top_k: Option<u32>,
}

pub fn sampling_overrides(params: &MessageCreateParams) -> Result<SamplingOverrides, String> {
    let value = serde_json::to_value(params).map_err(|err| err.to_string())?;
    let number = |key: &str| -> Result<Option<f64>, String> {
        match value.get(key).filter(|v| !v.is_null()) {
            None => Ok(None),
            Some(v) => v
                .as_f64()
                .filter(|n| n.is_finite())
                .map(Some)
                .ok_or_else(|| format!("`{key}` must be a number")),
        }
    };
    let top_k = match value.get("top_k").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => Some(
            serde_json::from_value::<u32>(v.clone())
                .map_err(|_| "`top_k` must be a non-negative integer".to_owned())?,
        ),
    };
    Ok(SamplingOverrides {
        temperature: number("temperature")?,
        top_p: number("top_p")?,
        top_k,
    })
}
