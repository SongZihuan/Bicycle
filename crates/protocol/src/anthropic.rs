//! Minimal Anthropic Messages API types.
//!
//! Only the subset Bicycle serves is modeled: text in, text out, one content
//! block, no tools. Requests are parsed permissively (unknown content block
//! types keep their raw fields and lose only their non-text parts); responses
//! and SSE events serialize exactly as the Anthropic SDK expects.

use serde::{Deserialize, Serialize};

pub const TYPE_MESSAGE: &str = "message";
pub const TYPE_ERROR: &str = "error";
pub const BLOCK_TEXT: &str = "text";

// ============================================================================
// Messages
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

/// One content block. Unknown block types (images, tool_use, ...) deserialize
/// into `kind` + `extra` and contribute no text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContentBlock {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl ContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            kind: BLOCK_TEXT.into(),
            text: Some(text.into()),
            extra: serde_json::Map::new(),
        }
    }
}

/// `content` of a message: a plain string or a list of content blocks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

impl MessageContent {
    /// Text of all text blocks joined; non-text blocks are dropped.
    pub fn text(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Blocks(blocks) => blocks
                .iter()
                .filter_map(|block| block.text.as_deref())
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: MessageContent,
}

impl Message {
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: MessageContent::Text(text.into()),
        }
    }

    pub fn text(&self) -> String {
        self.content.text()
    }
}

/// Top-level `system` prompt: a plain string or a list of text blocks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SystemPrompt {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

impl SystemPrompt {
    pub fn text(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Blocks(blocks) => blocks
                .iter()
                .filter_map(|block| block.text.as_deref())
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

// ============================================================================
// Request
// ============================================================================

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Metadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessagesRequest {
    pub model: String,
    pub messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<SystemPrompt>,
    /// Required by the real API; Bicycle falls back to the configured default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_sequences: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Metadata>,
    /// Bicycle extension: the durable chat session this request belongs to.
    /// When set, the router persists the turn to the session history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Parsed only so the router can reject it explicitly (V1 has no tool
    /// engine); keeping the raw value avoids losing unknown shapes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<serde_json::Value>,
}

impl MessagesRequest {
    pub fn is_streaming(&self) -> bool {
        self.stream.unwrap_or(false)
    }

    /// Affinity key for session stickiness: the Bicycle session extension,
    /// then the Anthropic user id.
    pub fn affinity(&self) -> Option<&str> {
        self.session_id
            .as_deref()
            .or(self.metadata.as_ref().and_then(|m| m.user_id.as_deref()))
    }
}

// ============================================================================
// Response
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u32,
    pub output_tokens: u32,
}

impl Usage {
    pub fn new(input_tokens: u32, output_tokens: u32) -> Self {
        Self {
            input_tokens,
            output_tokens,
        }
    }
}

/// Wire form of [`Usage`] inside `message_delta` (output side only).
pub type OutputUsage = Usage;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    StopSequence,
    ToolUse,
}

/// One block of an assistant response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseBlock {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
}

impl ResponseBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessagesResponse {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub role: Role,
    pub model: String,
    pub content: Vec<ResponseBlock>,
    pub stop_reason: Option<StopReason>,
    pub stop_sequence: Option<String>,
    pub usage: Usage,
}

impl MessagesResponse {
    pub fn new(id: impl Into<String>, model: impl Into<String>, usage: Usage) -> Self {
        Self {
            id: id.into(),
            kind: TYPE_MESSAGE.into(),
            role: Role::Assistant,
            model: model.into(),
            content: Vec::new(),
            stop_reason: None,
            stop_sequence: None,
            usage,
        }
    }
}

// ============================================================================
// Streaming events
// ============================================================================

/// One SSE event body; the event name equals the `type` field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    MessageStart {
        message: MessagesResponse,
    },
    ContentBlockStart {
        index: u32,
        content_block: ContentBlockStart,
    },
    ContentBlockDelta {
        index: u32,
        delta: ContentBlockDelta,
    },
    ContentBlockStop {
        index: u32,
    },
    MessageDelta {
        delta: MessageDelta,
        usage: OutputUsage,
    },
    MessageStop,
    Error {
        error: ErrorDetail,
    },
}

impl StreamEvent {
    /// SSE `event:` name for this event.
    pub fn event_name(&self) -> &'static str {
        match self {
            Self::MessageStart { .. } => "message_start",
            Self::ContentBlockStart { .. } => "content_block_start",
            Self::ContentBlockDelta { .. } => "content_block_delta",
            Self::ContentBlockStop { .. } => "content_block_stop",
            Self::MessageDelta { .. } => "message_delta",
            Self::MessageStop => "message_stop",
            Self::Error { .. } => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlockStart {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
}

impl ContentBlockStart {
    pub fn text() -> Self {
        Self::Text {
            text: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlockDelta {
    TextDelta { text: String },
    InputJsonDelta { partial_json: String },
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MessageDelta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_sequence: Option<String>,
}

/// SSE terminator sent after `message_stop`.
pub const SSE_DONE: &str = "[DONE]";

// ============================================================================
// Errors
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorDetail {
    #[serde(rename = "type")]
    pub kind: String,
    pub message: String,
}

impl ErrorDetail {
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorResponse {
    #[serde(rename = "type")]
    pub kind: String,
    pub error: ErrorDetail,
}

impl ErrorResponse {
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: TYPE_ERROR.into(),
            error: ErrorDetail::new(kind, message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use serde_json::json;

    #[test]
    fn parses_realistic_request_and_ignores_unknown_fields() {
        let raw = json!({
            "model": "qwen2.5-7b-instruct-q4_k_m",
            "system": [{ "type": "text", "text": "You are helpful." }],
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "你好" }] },
                {
                    "role": "assistant",
                    "content": [{ "type": "text", "text": "你好！" }]
                },
                {
                    "role": "user",
                    "content": [
                        { "type": "image", "source": { "data": "..." } },
                        { "type": "text", "text": "这张图里有什么？" }
                    ]
                }
            ],
            "max_tokens": 256,
            "temperature": 0.2,
            "stop_sequences": ["END"],
            "stream": true,
            "metadata": { "user_id": "u1" },
            "tools": [{ "name": "x" }],
            "unknown_future_field": 1
        });

        let req: MessagesRequest = serde_json::from_value(raw).unwrap();
        assert_eq!(req.model, "qwen2.5-7b-instruct-q4_k_m");
        assert_eq!(req.system.as_ref().unwrap().text(), "You are helpful.");
        assert_eq!(req.messages.len(), 3);
        assert_eq!(req.messages[2].text(), "这张图里有什么？");
        assert!(req.is_streaming());
        assert_eq!(req.max_tokens, Some(256));
        assert_eq!(req.stop_sequences.as_deref().unwrap(), ["END"]);
        assert_eq!(req.affinity(), Some("u1"));
    }

    #[test]
    fn affinity_prefers_session_extension() {
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "m",
            "messages": [],
            "session_id": "s1",
            "metadata": { "user_id": "u1" }
        }))
        .unwrap();
        assert_eq!(req.affinity(), Some("s1"));
    }

    #[test]
    fn response_serializes_like_anthropic() {
        let mut response = MessagesResponse::new("msg_1", "qwen", Usage::new(10, 3));
        response.content.push(ResponseBlock::text("你好！"));
        response.stop_reason = Some(StopReason::EndTurn);

        let v: Value = serde_json::to_value(&response).unwrap();
        assert_eq!(v["type"], "message");
        assert_eq!(v["role"], "assistant");
        assert_eq!(v["content"][0]["type"], "text");
        assert_eq!(v["content"][0]["text"], "你好！");
        assert_eq!(v["stop_reason"], "end_turn");
        assert_eq!(v["usage"]["input_tokens"], 10);
        assert_eq!(v["usage"]["output_tokens"], 3);
        // The real API always carries `stop_sequence`, null when unset.
        assert!(v["stop_sequence"].is_null());
    }

    #[test]
    fn stream_events_serialize_with_type_tags() {
        let start = StreamEvent::MessageStart {
            message: MessagesResponse::new("msg_1", "qwen", Usage::new(10, 1)),
        };
        let v: Value = serde_json::to_value(&start).unwrap();
        assert_eq!(v["type"], "message_start");
        assert_eq!(v["message"]["type"], "message");
        assert_eq!(start.event_name(), "message_start");

        let delta = StreamEvent::ContentBlockDelta {
            index: 0,
            delta: ContentBlockDelta::TextDelta { text: "你".into() },
        };
        let v: Value = serde_json::to_value(&delta).unwrap();
        assert_eq!(v["type"], "content_block_delta");
        assert_eq!(v["delta"]["type"], "text_delta");

        let done = StreamEvent::MessageDelta {
            delta: MessageDelta {
                stop_reason: Some(StopReason::MaxTokens),
                stop_sequence: None,
            },
            usage: OutputUsage::new(0, 5),
        };
        let v: Value = serde_json::to_value(&done).unwrap();
        assert_eq!(v["type"], "message_delta");
        assert_eq!(v["delta"]["stop_reason"], "max_tokens");
        assert_eq!(v["usage"]["output_tokens"], 5);

        let stop = StreamEvent::MessageStop;
        assert_eq!(
            serde_json::to_value(&stop).unwrap(),
            json!({ "type": "message_stop" })
        );
    }

    #[test]
    fn error_shape() {
        let err = ErrorResponse::new("invalid_request_error", "bad model");
        let v: Value = serde_json::to_value(&err).unwrap();
        assert_eq!(v["type"], "error");
        assert_eq!(v["error"]["type"], "invalid_request_error");
        assert_eq!(v["error"]["message"], "bad model");
    }

    #[test]
    fn sse_done_marker() {
        assert_eq!(SSE_DONE, "[DONE]");
    }
}
