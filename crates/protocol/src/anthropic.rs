//! Anthropic-compatible wire types backed by the official `anthropic` SDK.

use std::ops::{Deref, DerefMut};

use anthropic::Nullable;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};

pub use anthropic::types::messages::{
    ContentBlock, ContentBlockDelta, ContentBlockDeltaEvent, ContentBlockParam,
    ContentBlockStartEvent, ContentBlockStartEventContentBlock, ContentBlockStopEvent,
    InputJsonDelta, Message, MessageContentParam, MessageCreateParams, MessageCreateSystem,
    MessageDeltaEvent, MessageDeltaEventDelta, MessageDeltaUsage, MessageParam, MessageStartEvent,
    MessageStopEvent, MessageStreamEvent, Metadata, StopReason, TextBlock, TextBlockParam,
    TextDelta, Tool, ToolChoice, ToolResultBlockParamContent, ToolUnion, ToolUseBlock, Usage,
};
pub use anthropic::types::shared::{ErrorObject, ErrorResponse};

pub type MessagesResponse = Message;
pub type StreamEvent = MessageStreamEvent;
pub const SSE_DONE: &str = "[DONE]";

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

/// `POST /v1/messages` request backed by the SDK [`MessageCreateParams`].
///
/// Fields and sampling behavior match the SDK: `temperature`/`top_p`/`top_k` are
/// not read (worker sampling uses server defaults) and `max_tokens` comes from
/// `params`. Only `stream` (SSE switch), `session_id` (Bicycle affinity) and raw
/// `tools`/`tool_choice` (for field-level error reporting) are layered on top.
#[derive(Debug, Clone)]
pub struct MessagesRequest {
    pub params: MessageCreateParams,
    pub stream: Option<bool>,
    pub session_id: Option<String>,
    pub tools: Option<Value>,
    pub tool_choice: Option<Value>,
}

impl Deref for MessagesRequest {
    type Target = MessageCreateParams;

    fn deref(&self) -> &Self::Target {
        &self.params
    }
}

impl DerefMut for MessagesRequest {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.params
    }
}

impl MessagesRequest {
    pub fn is_streaming(&self) -> bool {
        self.stream.unwrap_or(false)
    }

    pub fn model_name(&self) -> &str {
        self.params.model.as_str()
    }

    pub fn model_name_owned(&self) -> String {
        self.model_name().to_owned()
    }

    /// Session affinity key: `session_id` extension, then `metadata.user_id`.
    pub fn affinity(&self) -> Option<&str> {
        self.session_id.as_deref().or_else(|| {
            self.metadata.as_ref().and_then(|m| match &m.user_id {
                Nullable::Some(id) => Some(id.as_str()),
                Nullable::Null | Nullable::Unset => None,
            })
        })
    }
}

impl<'de> Deserialize<'de> for MessagesRequest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut value = Value::deserialize(deserializer)?;
        let mut take = |key: &str| -> Value {
            value
                .as_object_mut()
                .and_then(|map| map.remove(key))
                .unwrap_or(Value::Null)
        };
        fn opt<T: serde::de::DeserializeOwned>(v: Value) -> Result<Option<T>, serde_json::Error> {
            serde_json::from_value(v)
        }
        fn non_null(v: Value) -> Option<Value> {
            (!v.is_null()).then_some(v)
        }

        let stream = opt::<bool>(take("stream")).map_err(serde::de::Error::custom)?;
        let session_id = opt::<String>(take("session_id")).map_err(serde::de::Error::custom)?;
        let tools = non_null(take("tools"));
        let tool_choice = non_null(take("tool_choice"));

        let params: MessageCreateParams =
            serde_json::from_value(value).map_err(serde::de::Error::custom)?;
        Ok(Self {
            params,
            stream,
            session_id,
            tools,
            tool_choice,
        })
    }
}

impl Serialize for MessagesRequest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut value = serde_json::to_value(&self.params).map_err(serde::ser::Error::custom)?;
        if let Some(stream) = self.stream {
            value["stream"] = Value::Bool(stream);
        }
        for (key, val) in [
            ("session_id", self.session_id.clone().map(Value::String)),
            ("tools", self.tools.clone()),
            ("tool_choice", self.tool_choice.clone()),
        ] {
            if let Some(val) = val {
                value[key] = val;
            }
        }
        value.serialize(serializer)
    }
}
