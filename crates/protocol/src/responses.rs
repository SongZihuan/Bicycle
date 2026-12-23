//! OpenAI Responses API wire types backed by `async-openai`'s SDK types.

use std::ops::{Deref, DerefMut};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};

pub use async_openai::types::chat::StopConfiguration;
pub use async_openai::types::responses::{
    AssistantRole, CreateResponse, IncompleteDetails, InputItem, InputParam, Instructions,
    OutputContent, OutputItem, OutputMessage, OutputMessageContent, OutputStatus,
    OutputTextContent, Response, ResponseContentPartAddedEvent, ResponseContentPartDoneEvent,
    ResponseCreatedEvent, ResponseError, ResponseErrorCode, ResponseFailedEvent,
    ResponseOutputItemDoneEvent, ResponseStreamEvent, ResponseTextDeltaEvent,
    ResponseTextDoneEvent, Status as ResponseStatus,
};
pub use async_openai::types::responses::{ResponseCompletedEvent, ResponseUsage};

pub type Stop = StopConfiguration;
pub const SSE_DONE: &str = "[DONE]";

/// Simplified view of one message input item (extracted from SDK `InputParam`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputMessageText {
    pub kind: String,
    pub role: String,
    pub text: String,
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Flatten an `InputParam` into `(kind, role, text)` entries for chat conversion.
pub fn input_messages(input: &InputParam) -> Vec<InputMessageText> {
    match input {
        InputParam::Text(text) => vec![InputMessageText {
            kind: "message".to_owned(),
            role: "user".to_owned(),
            text: text.clone(),
        }],
        InputParam::Items(items) => items
            .iter()
            .map(|item| {
                let value = serde_json::to_value(item).unwrap_or(Value::Null);
                InputMessageText {
                    kind: value
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("message")
                        .to_owned(),
                    role: value
                        .get("role")
                        .and_then(Value::as_str)
                        .unwrap_or("user")
                        .to_owned(),
                    text: value.get("content").map(content_text).unwrap_or_default(),
                }
            })
            .collect(),
    }
}

/// `POST /v1/responses` request wrapping the SDK [`CreateResponse`].
///
/// `stop` (not part of the SDK's `CreateResponse`), `session_id` and `input`
/// optionality live on the wrapper. `tools` stays raw JSON so the router can
/// reject tool requests with its own error body instead of a serde error.
#[derive(Debug, Clone)]
pub struct ResponsesRequest {
    pub params: CreateResponse,
    pub input: Option<InputParam>,
    pub stop: Option<Stop>,
    pub session_id: Option<String>,
    pub tools: Option<Value>,
}

impl Deref for ResponsesRequest {
    type Target = CreateResponse;

    fn deref(&self) -> &Self::Target {
        &self.params
    }
}

impl DerefMut for ResponsesRequest {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.params
    }
}

impl ResponsesRequest {
    pub fn is_streaming(&self) -> bool {
        self.stream.unwrap_or(false)
    }

    pub fn model_name(&self) -> &str {
        self.model.as_deref().unwrap_or("")
    }
}

impl<'de> Deserialize<'de> for ResponsesRequest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut value = Value::deserialize(deserializer)?;
        let mut take = |key: &str| -> Value {
            value
                .as_object_mut()
                .and_then(|map| map.remove(key))
                .unwrap_or(Value::Null)
        };
        let input_raw = take("input");
        let input = if input_raw.is_null() {
            None
        } else {
            Some(
                serde_json::from_value::<InputParam>(input_raw)
                    .map_err(serde::de::Error::custom)?,
            )
        };
        let stop = serde_json::from_value::<Option<Stop>>(take("stop"))
            .map_err(serde::de::Error::custom)?;
        let session_id = serde_json::from_value::<Option<String>>(take("session_id"))
            .map_err(serde::de::Error::custom)?;
        let tools = take("tools");
        let tools = (!tools.is_null()).then_some(tools);

        // `CreateResponse.input` is non-optional on the SDK type; feed a stub
        // when the client omitted `input` so router can emit its own 400.
        value["input"] = match &input {
            Some(input) => serde_json::to_value(input).map_err(serde::de::Error::custom)?,
            None => Value::String(String::new()),
        };
        let params: CreateResponse =
            serde_json::from_value(value).map_err(serde::de::Error::custom)?;
        Ok(Self {
            params,
            input,
            stop,
            session_id,
            tools,
        })
    }
}

impl Serialize for ResponsesRequest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut value = serde_json::to_value(&self.params).map_err(serde::ser::Error::custom)?;
        match &self.input {
            Some(input) => {
                value["input"] = serde_json::to_value(input).map_err(serde::ser::Error::custom)?
            }
            None => {
                if let Some(map) = value.as_object_mut() {
                    map.remove("input");
                }
            }
        }
        if let Some(stop) = &self.stop {
            value["stop"] = serde_json::to_value(stop).map_err(serde::ser::Error::custom)?;
        }
        if let Some(session_id) = &self.session_id {
            value["session_id"] = Value::String(session_id.clone());
        }
        if let Some(tools) = &self.tools {
            value["tools"] = tools.clone();
        }
        value.serialize(serializer)
    }
}

pub fn response_usage(prompt_tokens: u32, completion_tokens: u32) -> ResponseUsage {
    ResponseUsage {
        input_tokens: prompt_tokens,
        output_tokens: completion_tokens,
        total_tokens: prompt_tokens + completion_tokens,
        input_tokens_details: Default::default(),
        output_tokens_details: Default::default(),
    }
}

pub fn new_response(
    id: impl Into<String>,
    model: impl Into<String>,
    created_at: u64,
    status: ResponseStatus,
) -> Response {
    let status = match status {
        ResponseStatus::Completed => "completed",
        ResponseStatus::Failed => "failed",
        ResponseStatus::InProgress => "in_progress",
        ResponseStatus::Cancelled => "cancelled",
        ResponseStatus::Queued => "queued",
        ResponseStatus::Incomplete => "incomplete",
    };
    serde_json::from_value(json!({
        "id": id.into(),
        "object": "response",
        "created_at": created_at,
        "model": model.into(),
        "status": status,
        "output": [],
    }))
    .expect("minimal response JSON matches SDK Response")
}

pub fn output_text(text: impl Into<String>) -> OutputTextContent {
    OutputTextContent {
        text: text.into(),
        ..Default::default()
    }
}

pub fn output_part(text: impl Into<String>) -> OutputContent {
    OutputContent::OutputText(output_text(text))
}

pub fn output_message_part(text: impl Into<String>) -> OutputMessageContent {
    OutputMessageContent::OutputText(output_text(text))
}

pub fn output_message(
    id: &str,
    status: OutputStatus,
    content: Vec<OutputMessageContent>,
) -> OutputItem {
    OutputItem::Message(OutputMessage {
        id: id.to_owned(),
        status,
        role: AssistantRole::default(),
        content,
        phase: None,
    })
}

pub fn event_name(event: &ResponseStreamEvent) -> &'static str {
    match event {
        ResponseStreamEvent::ResponseCreated(_) => "response.created",
        ResponseStreamEvent::ResponseCompleted(_) => "response.completed",
        ResponseStreamEvent::ResponseFailed(_) => "response.failed",
        ResponseStreamEvent::ResponseOutputItemDone(_) => "response.output_item.done",
        ResponseStreamEvent::ResponseContentPartAdded(_) => "response.content_part.added",
        ResponseStreamEvent::ResponseOutputTextDelta(_) => "response.output_text.delta",
        ResponseStreamEvent::ResponseOutputTextDone(_) => "response.output_text.done",
        ResponseStreamEvent::ResponseContentPartDone(_) => "response.content_part.done",
        _ => "response.event",
    }
}

pub fn response_created(seq: u64, response: Response) -> ResponseStreamEvent {
    ResponseStreamEvent::ResponseCreated(ResponseCreatedEvent {
        sequence_number: seq,
        response,
    })
}

pub fn response_completed(seq: u64, response: Response) -> ResponseStreamEvent {
    ResponseStreamEvent::ResponseCompleted(ResponseCompletedEvent {
        sequence_number: seq,
        response,
    })
}

pub fn response_failed(seq: u64, response: Response) -> ResponseStreamEvent {
    ResponseStreamEvent::ResponseFailed(ResponseFailedEvent {
        sequence_number: seq,
        response,
    })
}

pub fn response_output_item_done(seq: u64, index: u32, item: OutputItem) -> ResponseStreamEvent {
    ResponseStreamEvent::ResponseOutputItemDone(ResponseOutputItemDoneEvent {
        sequence_number: seq,
        output_index: index,
        item,
    })
}

pub fn response_content_part_added(
    seq: u64,
    item_id: &str,
    part: OutputContent,
) -> ResponseStreamEvent {
    ResponseStreamEvent::ResponseContentPartAdded(ResponseContentPartAddedEvent {
        sequence_number: seq,
        item_id: item_id.to_owned(),
        output_index: 0,
        content_index: 0,
        part,
    })
}

pub fn response_content_part_done(
    seq: u64,
    item_id: &str,
    part: OutputContent,
) -> ResponseStreamEvent {
    ResponseStreamEvent::ResponseContentPartDone(ResponseContentPartDoneEvent {
        sequence_number: seq,
        item_id: item_id.to_owned(),
        output_index: 0,
        content_index: 0,
        part,
    })
}

pub fn response_output_text_delta(
    seq: u64,
    item_id: &str,
    delta: impl Into<String>,
) -> ResponseStreamEvent {
    ResponseStreamEvent::ResponseOutputTextDelta(ResponseTextDeltaEvent {
        sequence_number: seq,
        item_id: item_id.to_owned(),
        output_index: 0,
        content_index: 0,
        delta: delta.into(),
        logprobs: None,
    })
}

pub fn response_output_text_done(
    seq: u64,
    item_id: &str,
    text: impl Into<String>,
) -> ResponseStreamEvent {
    ResponseStreamEvent::ResponseOutputTextDone(ResponseTextDoneEvent {
        sequence_number: seq,
        item_id: item_id.to_owned(),
        output_index: 0,
        content_index: 0,
        text: text.into(),
        logprobs: None,
    })
}
