//! OpenAI Responses API wire types backed by `async-openai`'s SDK types.

use serde_json::{Value, json};

pub use async_openai::types::chat::StopConfiguration;
pub use async_openai::types::responses::{
    AssistantRole, CreateResponse, FunctionTool, FunctionToolCall, IncompleteDetails, InputItem,
    InputParam, Instructions, OutputContent, OutputItem, OutputMessage, OutputMessageContent,
    OutputStatus, OutputTextContent, Response, ResponseContentPartAddedEvent,
    ResponseContentPartDoneEvent, ResponseCreatedEvent, ResponseError, ResponseErrorCode,
    ResponseFailedEvent, ResponseFunctionCallArgumentsDeltaEvent,
    ResponseFunctionCallArgumentsDoneEvent, ResponseOutputItemAddedEvent,
    ResponseOutputItemDoneEvent, ResponseStreamEvent, ResponseTextDeltaEvent,
    ResponseTextDoneEvent, Status as ResponseStatus, TextResponseFormatConfiguration,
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
        ResponseStreamEvent::ResponseInProgress(_) => "response.in_progress",
        ResponseStreamEvent::ResponseOutputItemAdded(_) => "response.output_item.added",
        ResponseStreamEvent::ResponseOutputItemDone(_) => "response.output_item.done",
        ResponseStreamEvent::ResponseFunctionCallArgumentsDelta(_) => {
            "response.function_call_arguments.delta"
        }
        ResponseStreamEvent::ResponseFunctionCallArgumentsDone(_) => {
            "response.function_call_arguments.done"
        }
        ResponseStreamEvent::ResponseContentPartAdded(_) => "response.content_part.added",
        ResponseStreamEvent::ResponseOutputTextDelta(_) => "response.output_text.delta",
        ResponseStreamEvent::ResponseOutputTextDone(_) => "response.output_text.done",
        ResponseStreamEvent::ResponseContentPartDone(_) => "response.content_part.done",
        _ => "response.event",
    }
}

/// Function-call output item (`type: "function_call"`).
pub fn output_function_call(
    item_id: &str,
    call_id: &str,
    name: &str,
    arguments: &str,
    status: OutputStatus,
) -> OutputItem {
    OutputItem::FunctionCall(FunctionToolCall {
        arguments: arguments.to_owned(),
        call_id: call_id.to_owned(),
        namespace: None,
        name: name.to_owned(),
        id: Some(item_id.to_owned()),
        status: Some(status),
        caller: None,
        r#async: None,
    })
}

pub fn response_output_item_added(seq: u64, index: u32, item: OutputItem) -> ResponseStreamEvent {
    ResponseStreamEvent::ResponseOutputItemAdded(ResponseOutputItemAddedEvent {
        sequence_number: seq,
        output_index: index,
        item,
    })
}

pub fn response_function_call_arguments_delta(
    seq: u64,
    item_id: &str,
    output_index: u32,
    delta: impl Into<String>,
) -> ResponseStreamEvent {
    ResponseStreamEvent::ResponseFunctionCallArgumentsDelta(
        ResponseFunctionCallArgumentsDeltaEvent {
            sequence_number: seq,
            item_id: item_id.to_owned(),
            output_index,
            delta: delta.into(),
        },
    )
}

pub fn response_function_call_arguments_done(
    seq: u64,
    item_id: &str,
    name: Option<String>,
    output_index: u32,
    arguments: impl Into<String>,
) -> ResponseStreamEvent {
    ResponseStreamEvent::ResponseFunctionCallArgumentsDone(ResponseFunctionCallArgumentsDoneEvent {
        name,
        sequence_number: seq,
        item_id: item_id.to_owned(),
        output_index,
        arguments: arguments.into(),
    })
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
    output_index: u32,
    part: OutputContent,
) -> ResponseStreamEvent {
    ResponseStreamEvent::ResponseContentPartAdded(ResponseContentPartAddedEvent {
        sequence_number: seq,
        item_id: item_id.to_owned(),
        output_index,
        content_index: 0,
        part,
    })
}

pub fn response_content_part_done(
    seq: u64,
    item_id: &str,
    output_index: u32,
    part: OutputContent,
) -> ResponseStreamEvent {
    ResponseStreamEvent::ResponseContentPartDone(ResponseContentPartDoneEvent {
        sequence_number: seq,
        item_id: item_id.to_owned(),
        output_index,
        content_index: 0,
        part,
    })
}

pub fn response_output_text_delta(
    seq: u64,
    item_id: &str,
    output_index: u32,
    delta: impl Into<String>,
) -> ResponseStreamEvent {
    ResponseStreamEvent::ResponseOutputTextDelta(ResponseTextDeltaEvent {
        sequence_number: seq,
        item_id: item_id.to_owned(),
        output_index,
        content_index: 0,
        delta: delta.into(),
        logprobs: None,
    })
}

pub fn response_output_text_done(
    seq: u64,
    item_id: &str,
    output_index: u32,
    text: impl Into<String>,
) -> ResponseStreamEvent {
    ResponseStreamEvent::ResponseOutputTextDone(ResponseTextDoneEvent {
        sequence_number: seq,
        item_id: item_id.to_owned(),
        output_index,
        content_index: 0,
        text: text.into(),
        logprobs: None,
    })
}
