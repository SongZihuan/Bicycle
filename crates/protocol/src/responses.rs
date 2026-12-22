//! Minimal OpenAI Responses API types.
//!
//! Only the text subset Bicycle serves is modeled: `input` as plain text or
//! message items, `instructions` as the system prompt, one assistant message
//! on output. Tools, reasoning, and background mode are rejected explicitly
//! by the router. Unknown request fields are ignored; responses carry the
//! full field set the OpenAI SDK expects.

use serde::{Deserialize, Serialize};

use crate::openai::{ItemContentInput, Stop, Usage};

pub const OBJECT_RESPONSE: &str = "response";
pub const OBJECT_RESPONSE_MESSAGE: &str = "message";
pub const CONTENT_OUTPUT_TEXT: &str = "output_text";

// ============================================================================
// Request
// ============================================================================

/// `input`: a plain string or a list of conversation items.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Input {
    Text(String),
    Items(Vec<InputItem>),
}

impl Input {
    /// Input items, empty for plain-text input.
    pub fn items(&self) -> Vec<InputItem> {
        match self {
            Self::Text(text) => vec![InputItem::user(text.clone())],
            Self::Items(items) => items.clone(),
        }
    }
}

/// One input item. Message items carry `role` + `content`; `function_call`
/// and friends deserialize but are rejected by the router (no tool engine).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InputItem {
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<ItemContentInput>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl InputItem {
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            kind: Some("message".into()),
            role: Some("user".into()),
            content: Some(ItemContentInput::Text(text.into())),
            extra: serde_json::Map::new(),
        }
    }

    /// Message text, empty when the item carries no content.
    pub fn text(&self) -> String {
        self.content
            .as_ref()
            .map(ItemContentInput::text)
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResponsesRequest {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Input>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<Stop>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_response_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    /// Parsed only so the router can reject it explicitly (V1 has no tool
    /// engine); keeping the raw value avoids losing unknown shapes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<serde_json::Value>,
    /// Bicycle extension: the durable chat session this request belongs to.
    /// When set, the router persists the turn to the session history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

impl ResponsesRequest {
    pub fn is_streaming(&self) -> bool {
        self.stream.unwrap_or(false)
    }
}

// ============================================================================
// Response
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseStatus {
    InProgress,
    Completed,
    Incomplete,
    Failed,
    Cancelled,
    Expired,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputText {
    #[serde(rename = "type")]
    pub kind: String,
    pub text: String,
    pub annotations: Vec<serde_json::Value>,
}

impl OutputText {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            kind: CONTENT_OUTPUT_TEXT.into(),
            text: text.into(),
            annotations: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputMessage {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub status: String,
    pub role: String,
    pub content: Vec<OutputText>,
}

impl OutputMessage {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind: OBJECT_RESPONSE_MESSAGE.into(),
            status: "in_progress".into(),
            role: "assistant".into(),
            content: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResponseUsage {
    pub input_tokens: u32,
    pub input_tokens_details: InputTokensDetails,
    pub output_tokens: u32,
    pub output_tokens_details: OutputTokensDetails,
    pub total_tokens: u32,
}

impl ResponseUsage {
    pub fn new(input_tokens: u32, output_tokens: u32) -> Self {
        Self {
            input_tokens,
            input_tokens_details: InputTokensDetails { cached_tokens: 0 },
            output_tokens,
            output_tokens_details: OutputTokensDetails {
                reasoning_tokens: 0,
            },
            total_tokens: input_tokens + output_tokens,
        }
    }

    pub fn from_usage(usage: Usage) -> Self {
        Self::new(usage.prompt_tokens, usage.completion_tokens)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputTokensDetails {
    pub cached_tokens: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputTokensDetails {
    pub reasoning_tokens: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub id: String,
    pub object: String,
    pub created_at: u64,
    pub status: ResponseStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete_details: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    pub metadata: serde_json::Value,
    pub model: String,
    pub output: Vec<OutputMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    pub tool_choice: serde_json::Value,
    pub tools: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ResponseUsage>,
}

impl Response {
    pub fn new(id: impl Into<String>, model: impl Into<String>, created_at: u64) -> Self {
        Self {
            id: id.into(),
            object: OBJECT_RESPONSE.into(),
            created_at,
            status: ResponseStatus::InProgress,
            error: None,
            incomplete_details: None,
            instructions: None,
            metadata: serde_json::json!({}),
            model: model.into(),
            output: Vec::new(),
            max_output_tokens: None,
            temperature: None,
            top_p: None,
            tool_choice: serde_json::json!("auto"),
            tools: Vec::new(),
            usage: None,
        }
    }
}

// ============================================================================
// Streaming events
// ============================================================================

/// One SSE event body; the event name equals the `type` field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ResponseStreamEvent {
    #[serde(rename = "response.created")]
    ResponseCreated { response: Response },
    #[serde(rename = "response.output_item.done")]
    ResponseOutputItemDone {
        output_index: u32,
        item: OutputMessage,
    },
    #[serde(rename = "response.content_part.added")]
    ResponseContentPartAdded {
        item_id: String,
        output_index: u32,
        content_index: u32,
        part: OutputText,
    },
    #[serde(rename = "response.output_text.delta")]
    ResponseOutputTextDelta {
        item_id: String,
        output_index: u32,
        content_index: u32,
        delta: String,
    },
    #[serde(rename = "response.output_text.done")]
    ResponseOutputTextDone {
        item_id: String,
        output_index: u32,
        content_index: u32,
        text: String,
    },
    #[serde(rename = "response.content_part.done")]
    ResponseContentPartDone {
        item_id: String,
        output_index: u32,
        content_index: u32,
        part: OutputText,
    },
    #[serde(rename = "response.completed")]
    ResponseCompleted { response: Response },
    #[serde(rename = "response.failed")]
    ResponseFailed { response: Response },
}

impl ResponseStreamEvent {
    /// SSE `event:` name for this event.
    pub fn event_name(&self) -> &'static str {
        match self {
            Self::ResponseCreated { .. } => "response.created",
            Self::ResponseOutputItemDone { .. } => "response.output_item.done",
            Self::ResponseContentPartAdded { .. } => "response.content_part.added",
            Self::ResponseOutputTextDelta { .. } => "response.output_text.delta",
            Self::ResponseOutputTextDone { .. } => "response.output_text.done",
            Self::ResponseContentPartDone { .. } => "response.content_part.done",
            Self::ResponseCompleted { .. } => "response.completed",
            Self::ResponseFailed { .. } => "response.failed",
        }
    }
}

/// SSE terminator sent after the last event.
pub const SSE_DONE: &str = "[DONE]";

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use serde_json::json;

    #[test]
    fn parses_realistic_request_and_ignores_unknown_fields() {
        let raw = json!({
            "model": "qwen2.5-7b-instruct-q4_k_m",
            "instructions": "You are helpful.",
            "input": [
                { "role": "user", "content": "你好" },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "你好！" }]
                },
                {
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "继续" }]
                }
            ],
            "max_output_tokens": 256,
            "temperature": 0.2,
            "stop": ["END"],
            "stream": true,
            "tools": [{ "type": "function" }],
            "unknown_future_field": 1
        });

        let req: ResponsesRequest = serde_json::from_value(raw).unwrap();
        assert_eq!(req.model, "qwen2.5-7b-instruct-q4_k_m");
        assert_eq!(req.instructions.as_deref(), Some("You are helpful."));
        let items = req.input.as_ref().unwrap().items();
        assert_eq!(items.len(), 3);
        assert_eq!(items[2].text(), "继续");
        assert!(req.is_streaming());
        assert_eq!(req.max_output_tokens, Some(256));
    }

    #[test]
    fn response_serializes_like_openai() {
        let mut response = Response::new("resp_1", "qwen", 1_700_000_000);
        let mut message = OutputMessage::new("msg_1");
        message.status = "completed".into();
        message.content.push(OutputText::new("你好！"));
        response.output.push(message);
        response.status = ResponseStatus::Completed;
        response.usage = Some(ResponseUsage::new(10, 3));

        let v: Value = serde_json::to_value(&response).unwrap();
        assert_eq!(v["object"], "response");
        assert_eq!(v["status"], "completed");
        assert_eq!(v["output"][0]["type"], "message");
        assert_eq!(v["output"][0]["content"][0]["type"], "output_text");
        assert_eq!(v["output"][0]["content"][0]["text"], "你好！");
        assert_eq!(v["usage"]["total_tokens"], 13);
        assert_eq!(v["tool_choice"], "auto");
    }

    #[test]
    fn stream_events_serialize_with_dotted_types() {
        let created = ResponseStreamEvent::ResponseCreated {
            response: Response::new("resp_1", "qwen", 1),
        };
        let v: Value = serde_json::to_value(&created).unwrap();
        assert_eq!(v["type"], "response.created");
        assert_eq!(created.event_name(), "response.created");

        let delta = ResponseStreamEvent::ResponseOutputTextDelta {
            item_id: "msg_1".into(),
            output_index: 0,
            content_index: 0,
            delta: "你".into(),
        };
        let v: Value = serde_json::to_value(&delta).unwrap();
        assert_eq!(v["type"], "response.output_text.delta");
        assert_eq!(v["delta"], "你");

        let completed = ResponseStreamEvent::ResponseCompleted {
            response: Response::new("resp_1", "qwen", 1),
        };
        assert_eq!(
            serde_json::to_value(&completed).unwrap()["type"],
            "response.completed"
        );
    }
}
